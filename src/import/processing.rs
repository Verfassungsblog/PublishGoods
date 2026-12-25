use chrono::NaiveDate;
use hayagriva::io;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use vb_exchange::projects::BlockType;

use html5ever::tendril::TendrilSink;
use html5ever::{ParseOpts, QualName, parse_fragment};
use markup5ever::{Attribute, local_name, ns};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use pandoc::{InputFormat, InputKind, OutputFormat, OutputKind, PandocOutput};

use crate::db::repositories::{bibliography, persons, projects};
use crate::import::http_client;
#[cfg(feature = "language_detection")]
use crate::import::language_detection::{detect_language_for_blocks, detect_language_for_text};
use crate::import::link_converter;
use crate::import::wordpress::{
    Post, PostDataType, WordpressAPI, WordpressAPIContext, WordpressAPIError, WpAuthorIds, WpBio,
    WpFields,
};
use crate::projects::collab::{CollabManager, ServerMsg};
use crate::settings::Settings;
use crate::storage::BibEntryV3;
use crate::storage::project_storage::current::{BibEntryOrFolder, PersonUuidOrString};
use crate::storage::project_storage::sections::content::current::BlockData;
use crate::storage::project_storage::sections::content::current::NewContentBlock;
use crate::storage::project_storage::sections::migration::convert_contentblocks_to_yrs;
use crate::storage::project_storage::sections::{Section, SectionMetadata};
use crate::templates_editor::template::{
    CUSTOM_FIELD_KEY, CUSTOM_FIELD_VALUE, FieldRole, FieldValue, FieldValues, ProjectViews,
    TemplateLayout,
};
use crate::templates_editor::values;
use crate::utils::dedup::dedup_vec;
use crate::utils::timeout::{limit_from_seconds, with_timeout};
use log::{debug, error, warn};
#[cfg(not(feature = "language_detection"))]
use no_language_detection::{detect_language_for_blocks, detect_language_for_text};
use rocket::http::ContentType;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::task::spawn_blocking;
use vb_exchange::projects::{Biography, Identifier, IdentifierType, Keyword, Person, PersonScope};
use yrs::{ReadTxn, StateVector, Transact};

/// Where imported media files are stored and how content references them.
#[derive(Debug, Clone)]
pub struct MediaStore {
    /// Directory downloaded files are written to
    pub dir: PathBuf,
    /// URL prefix (without trailing slash) content uses to reference the files in `dir`
    pub url_prefix: String,
}

impl MediaStore {
    /// The uploads directory of a project in the project storage.
    pub fn for_project(settings: &Settings, project_id: uuid::Uuid) -> Self {
        MediaStore {
            dir: settings.project_uploads_dir(project_id),
            url_prefix: format!("/api/projects/{}/uploads", project_id),
        }
    }
}

/// A section that was imported into memory (nothing was persisted), together with the
/// bibliography entries its content cites.
#[derive(Debug)]
pub struct ImportedSection {
    pub section: Section,
    pub bib_entries: Vec<BibEntryV3>,
    /// Persons (with biographies) referenced by `section`'s authors that only exist in memory,
    /// because the section wasn't imported into a project. Empty otherwise.
    pub persons: Vec<Person>,
}

/// Where a WordPress post to import (or, for the external rendering api, render) is located.
/// The external variant names are part of that api's request JSON.
#[derive(Debug, Clone, Deserialize)]
pub enum WordpressPostLocation {
    /// Link to a post
    WordPressByURL(String),
    /// Host (without protocol) and slug of a single post
    WordPressBySlug { host: String, slug: String },
}

/// Import options that are not specific to where the content comes from.
#[derive(Debug, Clone, Copy)]
pub struct ContentImportOptions {
    pub convert_footnotes_to_endnotes: bool,
    pub shift_headings_up: bool,
    pub convert_links: bool,
    pub import_author_names: bool,
    /// If set, imported authors are created as persons scoped to this project (including their
    /// biographies). Without it, they are kept in memory as [`ImportedSection::persons`].
    pub person_project_id: Option<uuid::Uuid>,
}

/// Struct wrapping all import jobs
pub struct ImportProcessor {
    /// Copy of the global settings
    settings: Settings,
    /// Postgres connection pool
    pool: sqlx::PgPool,
    /// Tells the open editors of a project about imported sections
    collab: Arc<CollabManager>,
    /// Queue of import jobs that are still waiting for a worker thread
    pub job_queue: RwLock<VecDeque<ImportJob>>,
    /// HashMap with information about jobs currently running or finished/failed
    pub job_archive: RwLock<HashMap<uuid::Uuid, ImportStatus>>,
}

/// Represents the current status for an important job
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ImportStatus {
    /// The job is queued in the worker queue
    Pending,
    /// Posts are requested and transferred from a wordpress host
    RequestWPPosts,
    /// Content is being processed and converted
    Processing(ProcessingDetails),
    /// The job completed successfully
    Complete,
    /// The job failed
    Failed(ImportError),
}

/// Contains number of the item currently processed and the total number of items to process
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessingDetails {
    /// Number of item currently processed
    pub current: usize,
    /// Total number of items to process. Will be None for WordpressFilter requests since we can't know the exact number of posts
    pub total: Option<usize>,
}

impl ProcessingDetails {
    pub fn new(current: usize, total: Option<usize>) -> Self {
        ProcessingDetails { current, total }
    }
}

/// Contains errors that may occur on imports
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ImportError {
    /// The mime type is not supported or couldn't be read / guessed
    UnsupportedFileType,
    /// The file couldn't be opened or read
    InvalidFile,
    /// The bib file couldn't be opened or read
    BibFileInvalid,
    /// Pandoc couldn't be executed or failed
    PandocError,
    /// Couldn't parse the HTML produced after converting
    HtmlConversionFailed,
    /// An WordPress API error occurred
    WordPressApiError(WordpressAPIError),
    /// The target project to import to doesn't exist
    ProjectNotFound,
    /// A database error occurred while persisting imported content
    DatabaseError(String),
    /// The layout of the project has no section that may contain imported content (a view with
    /// the `Content` role)
    NoImportTarget,
    /// The import took longer than the configured `import_timeout`
    Timeout,
    /// Values given for the project (of an external rendering job) don't fit the layout of its
    /// template
    InvalidProjectValues(String),
}

impl From<WordpressAPIError> for ImportError {
    fn from(e: WordpressAPIError) -> Self {
        ImportError::WordPressApiError(e)
    }
}

impl From<crate::db::repositories::DbError> for ImportError {
    fn from(e: crate::db::repositories::DbError) -> Self {
        ImportError::DatabaseError(e.to_string())
    }
}

/// Where imported sections are stored: below `parent_section_id` in the project, or below the
/// default target of its layout (see [`import_target`])
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImportDestination {
    pub project_id: uuid::Uuid,
    pub parent_section_id: Option<uuid::Uuid>,
}

impl From<uuid::Uuid> for ImportDestination {
    fn from(project_id: uuid::Uuid) -> Self {
        ImportDestination {
            project_id,
            parent_section_id: None,
        }
    }
}

/// Represents a import job with settings and an ['ImportJobData'] variant.
#[derive(Debug)]
pub struct ImportJob {
    /// ImportJob id, randomly generated
    pub id: uuid::Uuid,
    /// ID of the project to import into
    pub project_id: uuid::Uuid,
    /// Section to add the imported sections to, the default target of the layout if `None`
    pub parent_section_id: Option<uuid::Uuid>,
    /// Whether we should convert all footnotes to endnotes
    pub convert_footnotes_to_endnotes: bool,
    /// Whether we should shift all headings up 1 level (h2 becomes h1)
    pub shift_headings_up: bool,
    /// Whether we should try to convert links into citations
    pub convert_links: bool,
    /// Whether we should import author names
    pub import_author_names: bool,
    /// References where to find the items to imports
    pub import_data: ImportJobData,
}

/// Contains the references to Links/Files/Wordpress Filters to import
#[derive(Debug)]
pub enum ImportJobData {
    /// Import by a list of links to wordpress posts
    WordpressLinks(Vec<String>),
    /// Import by converting files via pandoc
    FileImport(FileImportData),
    /// Import by requesting posts matching filters from a wordpress host
    WordpressFilter(WordpressFilterData),
}

/// Filter settings for WordPress imports
#[derive(Serialize, Deserialize, Debug)]
pub struct WordpressFilterData {
    /// Host (without protocol) to get posts from
    pub wp_host: String,
    /// optional filter to only include posts before a date
    pub before: Option<NaiveDate>,
    /// optional filter to only include posts after a date
    pub after: Option<NaiveDate>,
    /// optional filter to only include posts in at least one of the specified categories
    pub include_categories: Option<Vec<usize>>,
    /// optional filter to exclude posts in at least one of the specified categories
    pub exclude_categories: Option<Vec<usize>>,
}

/// Holds data for an import from files to convert via pandoc
#[derive(Debug)]
pub struct FileImportData {
    /// List of (Path, ContentType) entries (one per section)
    pub files_to_process: VecDeque<(String, ContentType)>,
    /// optional path to an bib file to import
    pub bib_file: Option<String>,
}

impl ImportProcessor {
    /// Collects all bibliography entries, including all transitive parents, keyed by their
    /// original hayagriva key.
    fn collect_bib_entries_with_parents(
        entries: impl IntoIterator<Item = hayagriva::Entry>,
    ) -> HashMap<String, hayagriva::Entry> {
        let mut by_key: HashMap<String, hayagriva::Entry> = HashMap::new();
        let mut queue: Vec<hayagriva::Entry> = entries.into_iter().collect();

        while let Some(entry) = queue.pop() {
            let key = entry.key().to_string();
            if by_key.contains_key(&key) {
                continue;
            }
            for parent in entry.parents().iter().cloned() {
                queue.push(parent);
            }
            by_key.insert(key, entry);
        }

        by_key
    }

    /// Converts the entries collected by [`Self::collect_bib_entries_with_parents`], giving each
    /// a fresh UUID and remapping their parents onto those UUIDs. Returns the key → UUID mapping
    /// together with the converted entries.
    fn convert_bib_entries(
        by_key: &HashMap<String, hayagriva::Entry>,
    ) -> (HashMap<String, uuid::Uuid>, Vec<BibEntryV3>) {
        let uuid_map: HashMap<String, uuid::Uuid> = by_key
            .keys()
            .map(|key| (key.clone(), uuid::Uuid::new_v4()))
            .collect();

        let converted = by_key
            .iter()
            .map(|(key, entry)| {
                let mut converted = BibEntryV3::from(entry);
                let entry_uuid = uuid_map[key];
                converted.key = entry_uuid;
                converted.parents = entry
                    .parents()
                    .iter()
                    .filter_map(|p| uuid_map.get(p.key()).copied())
                    .filter(|&p_uuid| p_uuid != entry_uuid)
                    .collect();
                converted
            })
            .collect();

        (uuid_map, converted)
    }

    /// Updates the import status of a job in the job archive.
    ///
    /// Acquires a write lock on the job archive and sets the status of the specified job ID to the given `new_status`.
    /// Overwrites any existing status for the job ID.
    ///
    /// # Arguments
    /// * `job_id` - The unique identifier of the import job to update.
    /// * `new_status` - The new status to assign to the job.
    fn update_import_status(&self, job_id: &uuid::Uuid, new_status: ImportStatus) {
        self.job_archive
            .write()
            .unwrap()
            .insert(*job_id, new_status);
    }

    /// Starts the background import processor and returns a shared instance of the processor.
    ///
    /// This function initializes an [`ImportProcessor`] with the given application [`Settings`] and a Postgres
    /// connection `pool`. It then spawns an asynchronous task that continuously monitors the import job queue.
    /// Whenever there are pending jobs and the number of running import threads is less than the configured maximum,
    /// it starts new asynchronous worker threads to process each import job concurrently. Each job is tracked in
    /// the `job_archive` map with its current [`ImportStatus`]. The thread count is adjusted atomically as jobs are picked up and finished.
    /// If no immediate job can be picked up, the loop waits for one second before checking again.
    ///
    /// # Arguments
    /// * `settings` - The application configuration containing, e.g., the maximum number of concurrent import threads.
    /// * `pool` - PostgreSQL connection pool used by the processor to read and persist project data.
    ///
    /// # Returns
    /// An `Arc<ImportProcessor>` that can be used to schedule new import jobs or query their progress.
    ///
    /// The background worker will run for the process lifetime, picking up and processing import jobs as
    /// they become available in the queue.
    /// Creates an `ImportProcessor` without starting the background worker. Useful for
    /// importing content into memory via the `fetch_*` functions.
    pub fn new(
        settings: Settings,
        pool: sqlx::PgPool,
        collab: Arc<CollabManager>,
    ) -> ImportProcessor {
        ImportProcessor {
            settings,
            pool,
            collab,
            job_queue: RwLock::new(VecDeque::new()),
            job_archive: RwLock::new(HashMap::new()),
        }
    }

    pub fn start(
        settings: Settings,
        pool: sqlx::PgPool,
        collab: Arc<CollabManager>,
    ) -> Arc<ImportProcessor> {
        let processor = Arc::new(ImportProcessor::new(settings, pool, collab));

        let processor_clone = processor.clone();
        tokio::spawn(async move {
            // Limits how many import jobs are processed concurrently.
            let slots = Arc::new(tokio::sync::Semaphore::new(
                processor_clone.settings.max_import_threads as usize,
            ));

            loop {
                // Check if there are any new jobs and a slot is free
                let job_queue_len = processor_clone.job_queue.read().unwrap().len();
                if job_queue_len > 0
                    && let Ok(permit) = Arc::clone(&slots).try_acquire_owned()
                {
                    debug!("Starting new import job...");

                    let proc_clone = processor_clone.clone();

                    tokio::spawn(async move {
                        // Held until the job finishes, freeing the slot again
                        let _permit = permit;
                        let job = match proc_clone.job_queue.write().unwrap().pop_front() {
                            Some(job) => job,
                            None => return,
                        };

                        let total_to_process = match &job.import_data {
                            ImportJobData::WordpressLinks(data) => Some(data.len()),
                            ImportJobData::FileImport(data) => Some(data.files_to_process.len()),
                            ImportJobData::WordpressFilter(_data) => None,
                        };

                        // Uploaded files this job owns. `process_job` normally cleans these up
                        // itself as it goes, but its future is dropped mid-execution on timeout,
                        // skipping that cleanup, so keep our own copy of the paths to sweep
                        // afterwards regardless of how the job ended.
                        let temp_files: Vec<String> = match &job.import_data {
                            ImportJobData::FileImport(data) => data
                                .files_to_process
                                .iter()
                                .map(|(path, _)| path.clone())
                                .chain(data.bib_file.clone())
                                .collect(),
                            _ => Vec::new(),
                        };

                        let status = ImportStatus::Processing(ProcessingDetails {
                            current: 0,
                            total: total_to_process,
                        });
                        proc_clone
                            .job_archive
                            .write()
                            .unwrap()
                            .insert(job.id, status);
                        let job_id = job.id;
                        let timeout_seconds = proc_clone.settings.import_timeout;
                        if with_timeout(
                            limit_from_seconds(timeout_seconds),
                            proc_clone.process_job(job),
                        )
                        .await
                        .is_err()
                        {
                            warn!(
                                "Import job {} timed out after {} seconds",
                                job_id, timeout_seconds
                            );
                            proc_clone.update_import_status(
                                &job_id,
                                ImportStatus::Failed(ImportError::Timeout),
                            );
                        }

                        for path in &temp_files {
                            if let Err(e) = tokio::fs::remove_file(path).await
                                && e.kind() != std::io::ErrorKind::NotFound
                            {
                                error!("Error removing temp file {}: {:?}", path, e);
                            }
                        }

                        debug!("Job finished");
                    });
                } else {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        });

        processor
    }

    /// Import WordPress posts by post links
    async fn process_wordpress_links(&self, job: ImportJob) {
        let job_data = match job.import_data {
            ImportJobData::WordpressLinks(links) => links,
            _ => unreachable!(),
        };

        let destination = match self
            .resolve_destination(ImportDestination {
                project_id: job.project_id,
                parent_section_id: job.parent_section_id,
            })
            .await
        {
            Ok(destination) => destination,
            Err(e) => {
                self.update_import_status(&job.id, ImportStatus::Failed(e));
                return;
            }
        };
        let total_num = job_data.len();
        for (num, link) in job_data.iter().enumerate() {
            debug!("Importing wordpress URL: {}", link);
            // Update import status
            self.update_import_status(
                &job.id,
                ImportStatus::Processing(ProcessingDetails::new(num, Some(total_num))),
            );
            if let Err(e) = self
                .import_by_url(
                    link,
                    &destination,
                    job.convert_footnotes_to_endnotes,
                    job.shift_headings_up,
                    job.convert_links,
                    job.import_author_names,
                )
                .await
            {
                error!("Import failed: {:?}", e);
                self.update_import_status(&job.id, ImportStatus::Failed(e));
                return;
            }
        }
        self.update_import_status(&job.id, ImportStatus::Complete);
    }

    /// Import content from files via Pandoc.
    /// Optionally imports bibliography entries from bibtex
    async fn process_file_import(&self, job: ImportJob) {
        let job_data = match job.import_data {
            ImportJobData::FileImport(data) => data,
            _ => unreachable!(),
        };

        // Import bib entries from file if present
        if let Some(bib_file) = job_data.bib_file {
            match self.import_bib_entries(job.project_id, &bib_file).await {
                Ok(_) => {
                    debug!("Bib entries imported successfully");
                }
                Err(e) => {
                    warn!("Error importing bib entries: {:?}", e);
                    self.update_import_status(&job.id, ImportStatus::Failed(e));
                    return;
                }
            }

            // Remove bib file
            if let Err(e) = tokio::fs::remove_file(bib_file).await {
                error!("Error deleting bib file: {:?}", e);
            }
        }

        let total_num = job_data.files_to_process.len();
        let destination = self
            .resolve_destination(ImportDestination {
                project_id: job.project_id,
                parent_section_id: job.parent_section_id,
            })
            .await;
        // the uploaded files are removed below in any case
        let mut failed = false;
        match destination {
            Err(e) => {
                self.update_import_status(&job.id, ImportStatus::Failed(e));
                failed = true;
            }
            Ok(destination) => {
                for (num, (file, content_type)) in job_data.files_to_process.iter().enumerate() {
                    debug!("Processing file: {}", file);

                    match self
                        .convert_file(
                            file,
                            content_type,
                            &destination,
                            job.convert_footnotes_to_endnotes,
                            job.shift_headings_up,
                            job.convert_links,
                        )
                        .await
                    {
                        Ok(_) => {
                            debug!("File processed successfully");
                            self.update_import_status(
                                &job.id,
                                ImportStatus::Processing(ProcessingDetails::new(
                                    num + 1,
                                    Some(total_num),
                                )),
                            )
                        }
                        Err(e) => {
                            warn!("Error processing file: {:?}", e);
                            self.update_import_status(&job.id, ImportStatus::Failed(e));
                            failed = true;
                            break;
                        }
                    }
                }
            }
        }
        for (file, _) in job_data.files_to_process.iter() {
            let res = tokio::fs::remove_file(file).await;
            if let Err(e) = res {
                error!("Error removing file from temp directory: {:?}", e);
            }
        }
        if !failed {
            self.update_import_status(&job.id, ImportStatus::Complete);
        }
    }

    /// Imports WordPress posts from a wordpress host by filter criteria
    async fn process_wordpress_filter(&self, job: ImportJob) {
        let job_data = match job.import_data {
            ImportJobData::WordpressFilter(data) => data,
            _ => unreachable!(),
        };

        // Load all posts matching filter (except categories)
        let api = match WordpressAPI::new(job_data.wp_host) {
            Ok(api) => api,
            Err(e) => {
                self.update_import_status(
                    &job.id,
                    ImportStatus::Failed(ImportError::WordPressApiError(e)),
                );
                return;
            }
        };

        self.update_import_status(&job.id, ImportStatus::RequestWPPosts);

        let data = match api
            .get_posts(
                WordpressAPIContext::View,
                None,
                job_data.after,
                None,
                job_data.before,
                None,
                None,
                job_data.include_categories,
                job_data.exclude_categories,
                None,
            )
            .await
        {
            Ok(data) => data,
            Err(e) => {
                warn!("Error fetching posts from WordpressAPI: {:?}", e);
                self.update_import_status(
                    &job.id,
                    ImportStatus::Failed(ImportError::WordPressApiError(e)),
                );
                return;
            }
        };

        let PostDataType::FullPosts(mut posts) = data.data else {
            unreachable!()
        };

        for post in posts.iter_mut() {
            api.enrich_post(post).await;
        }

        let number_of_posts = posts.len();

        let media = MediaStore::for_project(&self.settings, job.project_id);
        let options = ContentImportOptions {
            convert_footnotes_to_endnotes: job.convert_footnotes_to_endnotes,
            shift_headings_up: job.shift_headings_up,
            convert_links: job.convert_links,
            import_author_names: job.import_author_names,
            person_project_id: Some(job.project_id),
        };
        let destination = match self
            .resolve_destination(ImportDestination {
                project_id: job.project_id,
                parent_section_id: job.parent_section_id,
            })
            .await
        {
            Ok(destination) => destination,
            Err(e) => {
                self.update_import_status(&job.id, ImportStatus::Failed(e));
                return;
            }
        };
        for (num, post) in posts.into_iter().enumerate() {
            self.update_import_status(
                &job.id,
                ImportStatus::Processing(ProcessingDetails::new(num + 1, Some(number_of_posts))),
            );

            let result = async {
                let imported = self
                    .build_wp_post_with_authors(post, &api, &media, options)
                    .await?;
                self.persist_imported(&destination, imported).await
            }
            .await;
            if let Err(e) = result {
                error!("Error processing post for import: {:?}", e);
                self.update_import_status(&job.id, ImportStatus::Failed(e));
                return;
            }
        }
        self.update_import_status(&job.id, ImportStatus::Complete);
    }

    /// Processes an import job by delegating the job to the appropriate handler based on the type of import data.
    ///
    /// This asynchronous function accepts an `ImportJob`.
    /// Depending on the `import_data` variant present in the job, it will call the corresponding asynchronous processing function:
    /// - For `ImportJobData::WordpressLinks`, it processes links to WordPress posts.
    /// - For `ImportJobData::FileImport`, it processes file imports using Pandoc.
    /// - For `ImportJobData::WordpressFilter`, it processes filtered post imports from a WordPress host.
    ///
    /// # Arguments
    /// * `job` - The `ImportJob` to be processed, containing configuration and import data.
    async fn process_job(&self, job: ImportJob) {
        match projects::exists(&self.pool, job.project_id).await {
            Ok(true) => {}
            Ok(false) => {
                self.update_import_status(
                    &job.id,
                    ImportStatus::Failed(ImportError::ProjectNotFound),
                );
                return;
            }
            Err(e) => {
                error!("Couldn't check if project {} exists: {}", job.project_id, e);
                self.update_import_status(
                    &job.id,
                    ImportStatus::Failed(ImportError::DatabaseError(e.to_string())),
                );
                return;
            }
        }

        match job.import_data {
            ImportJobData::WordpressLinks(_) => self.process_wordpress_links(job).await,
            ImportJobData::FileImport(_) => self.process_file_import(job).await,
            ImportJobData::WordpressFilter(_) => self.process_wordpress_filter(job).await,
        }
    }

    /// Imports WordPress content referenced by a single URL into `destination`.
    ///
    /// If `url` points at a WordPress category page, every post in that category is fetched and
    /// imported as its own section. Otherwise `url` is treated as a link to a single post, which
    /// is fetched and imported. Author names are resolved from the WordPress API when
    /// `import_author_names` is set.
    ///
    /// # Errors
    /// Returns an [`ImportError`] if the URL is invalid, the WordPress API request fails, or
    /// importing the resolved post(s) fails.
    pub async fn import_by_url(
        &self,
        url: &str,
        destination: &ResolvedDestination,
        endnotes: bool,
        shift_headings_up: bool,
        convert_links: bool,
        import_author_names: bool,
    ) -> Result<(), ImportError> {
        let project_id = destination.project_id;
        let media = MediaStore::for_project(&self.settings, project_id);
        let imported = self
            .fetch_by_url(
                url,
                &media,
                ContentImportOptions {
                    convert_footnotes_to_endnotes: endnotes,
                    shift_headings_up,
                    convert_links,
                    import_author_names,
                    person_project_id: Some(project_id),
                },
            )
            .await?;
        for section in imported {
            self.persist_imported(destination, section).await?;
        }
        Ok(())
    }

    /// Fetches WordPress content from `location` and converts it into sections in memory,
    /// without persisting anything. Media is downloaded into `media`.
    pub async fn fetch_wordpress(
        &self,
        location: &WordpressPostLocation,
        media: &MediaStore,
        options: ContentImportOptions,
    ) -> Result<Vec<ImportedSection>, ImportError> {
        match location {
            WordpressPostLocation::WordPressByURL(url) => {
                self.fetch_by_url(url, media, options).await
            }
            WordpressPostLocation::WordPressBySlug { host, slug } => {
                let host = normalize_host(host).ok_or(ImportError::WordPressApiError(
                    WordpressAPIError::InvalidURL,
                ))?;
                let slug = slug.trim();
                if slug.is_empty() {
                    return Err(ImportError::WordPressApiError(
                        WordpressAPIError::InvalidURL,
                    ));
                }
                let api = WordpressAPI::new(host)?;
                Ok(vec![
                    self.fetch_single_post(&api, slug, media, options).await?,
                ])
            }
        }
    }

    /// Like [`Self::import_by_url`], but returns the imported sections instead of persisting them.
    async fn fetch_by_url(
        &self,
        url: &str,
        media: &MediaStore,
        options: ContentImportOptions,
    ) -> Result<Vec<ImportedSection>, ImportError> {
        let url = if url.ends_with("/") {
            url[..url.len() - 1].to_string()
        } else {
            url.to_string()
        };

        let parsed_url = url::Url::parse(&url)
            .map_err(|_| ImportError::WordPressApiError(WordpressAPIError::InvalidURL))?;
        let host = parsed_url.host().ok_or(ImportError::WordPressApiError(
            WordpressAPIError::InvalidURL,
        ))?;

        let api = WordpressAPI::new(host.to_string())?;
        let path = parsed_url.path();

        let slug = path.split("/").last().unwrap_or("");

        let mut imported = vec![];
        if path.starts_with("/category/") {
            debug!("Found category link. Trying to import all posts within category");
            let category = api
                .get_categories(
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(slug.to_string()),
                    None,
                    None,
                    None,
                )
                .await?;
            if category.len() != 1 {
                return Err(ImportError::WordPressApiError(WordpressAPIError::NotFound));
            }
            let category = category.first().unwrap();
            let response = api
                .get_posts(
                    WordpressAPIContext::View,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(vec![category.id]),
                    None,
                )
                .await?;
            let mut posts = match response.data {
                PostDataType::FullPosts(posts) => posts,
                _ => unreachable!(),
            };

            for post in posts.iter_mut() {
                api.enrich_post(post).await;
            }

            for post in posts {
                imported.push(
                    self.build_wp_post_with_authors(post, &api, media, options)
                        .await?,
                );
            }
        } else {
            debug!("Found non-category link. Trying to import single post");
            imported.push(self.fetch_single_post(&api, slug, media, options).await?);
        }
        Ok(imported)
    }

    /// Fetches the post with the given slug and converts it into a section in memory.
    async fn fetch_single_post(
        &self,
        api: &WordpressAPI,
        slug: &str,
        media: &MediaStore,
        options: ContentImportOptions,
    ) -> Result<ImportedSection, ImportError> {
        let post = self.get_wp_post_by_link(slug.to_string(), api).await?;
        debug!("Successfully downloaded wp post. Trying to resolve author names.");
        self.build_wp_post_with_authors(post, api, media, options)
            .await
    }

    /// Resolves author names (if requested) and converts the post into a section in memory.
    async fn build_wp_post_with_authors(
        &self,
        mut post: Post,
        api: &WordpressAPI,
        media: &MediaStore,
        options: ContentImportOptions,
    ) -> Result<ImportedSection, ImportError> {
        let resolved = if options.import_author_names {
            self.resolve_wp_authors(&mut post, api, options.person_project_id)
                .await
        } else {
            ResolvedAuthors::default()
        };
        self.build_wp_post(
            post,
            media,
            options.convert_footnotes_to_endnotes,
            options.shift_headings_up,
            options.convert_links,
            resolved.authors,
            resolved.persons,
        )
        .await
    }

    /// Resolves where sections imported to `destination` go in the layout of the project (see
    /// [`import_target`]). Once per job, as it reads the whole tree.
    async fn resolve_destination(
        &self,
        destination: ImportDestination,
    ) -> Result<ResolvedDestination, ImportError> {
        use crate::db::repositories::project_sections;
        let project_id = destination.project_id;
        let (layout, tree) = self.collab.reconcile(&self.pool, project_id, None).await?;
        let parent = match destination.parent_section_id {
            Some(parent_id) => {
                Some(project_sections::get(&self.pool, project_id, parent_id).await?)
            }
            None => None,
        };
        let target = import_target(
            &layout,
            &tree,
            parent
                .as_ref()
                .map(|parent| (parent.id, parent.view.as_str())),
        )?;
        Ok(ResolvedDestination {
            project_id,
            layout,
            target,
        })
    }

    /// Persists an [`ImportedSection`] (and the bibliography entries it cites) into a project:
    /// its values are stored in the fields with the matching roles of the target view (see
    /// [`import_into`]), what the layout has no field for is dropped and logged.
    async fn persist_imported(
        &self,
        destination: &ResolvedDestination,
        imported: ImportedSection,
    ) -> Result<(), ImportError> {
        use crate::db::repositories::project_sections;
        let ResolvedDestination {
            project_id,
            layout,
            target,
        } = destination;
        let project_id = *project_id;
        let converted = import_into(layout, &target.view, &imported.section);
        if !converted.dropped.is_empty() {
            info!(
                "Import into project {project_id}: the layout has no field for {} of `{}`, dropped.",
                converted.dropped.join(", "),
                imported.section.metadata.title
            );
        }

        self.persist_bib_entries(project_id, imported.bib_entries)
            .await;
        // the documents are written before their section exists, a failed insert leaves unused
        // files behind instead of sections without content
        for (doc, state) in &converted.docs {
            if !state.is_empty() {
                crate::db::section_content::write(&self.settings, *doc, state)
                    .await
                    .map_err(crate::db::repositories::DbError::from)?;
            }
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(crate::db::repositories::DbError::from)?;
        project_sections::add_child(
            &mut tx,
            project_id,
            target.parent_id,
            None,
            &converted.section,
        )
        .await?;
        tx.commit()
            .await
            .map_err(crate::db::repositories::DbError::from)?;
        self.collab
            .publish(project_id, None, ServerMsg::TreeChanged);
        Ok(())
    }

    /// Adds bibliography entries to a project. Failures are logged and skipped.
    async fn persist_bib_entries(&self, project_id: uuid::Uuid, entries: Vec<BibEntryV3>) {
        for entry in entries {
            if let Err(e) =
                bibliography::insert(&self.pool, project_id, &BibEntryOrFolder::BibEntry(entry))
                    .await
            {
                warn!("Couldn't save imported bibliography entry: {:?}", e);
            }
        }
    }

    /// Tries to resolve the author id from the wordpress api
    ///
    /// The post's authors and co-authors become persons including the biography WordPress returns
    /// for them, and the result contains `PersonUuid` variants. With a `project_id` the persons
    /// are stored scoped to that project; without one they are only returned in
    /// [`ResolvedAuthors::persons`]. If creating a person fails, the author is returned as
    /// `NameString` instead. Co-authors are removed from `post.coauthors`, so they aren't added a
    /// second time as plain names.
    async fn resolve_wp_authors(
        &self,
        post: &mut Post,
        api: &WordpressAPI,
        project_id: Option<uuid::Uuid>,
    ) -> ResolvedAuthors {
        debug!("Trying to resolve author names for post.");
        let mut authors = vec![];
        let mut new_persons = vec![];

        // Resolve author name
        let mut authors_names = vec![];
        if let Ok(author) = api.get_user(post.author).await {
            authors_names.push(author.name.trim().to_lowercase());
            let (first_names, last_names) = split_name(&author.name);
            authors.push(
                self.wp_author_to_person(
                    project_id,
                    &author.name,
                    first_names,
                    last_names,
                    author.biographies(),
                    author.identifiers(),
                    &mut new_persons,
                )
                .await,
            );
        }

        if let Some(coauthors) = post.coauthors.take() {
            // The post author usually also shows up in the coauthors list.
            let mut seen: Vec<String> = authors_names.clone();
            for coauthor in coauthors {
                let normalized = coauthor.display_name.trim().to_lowercase();
                if seen.contains(&normalized) {
                    continue;
                }
                seen.push(normalized);
                let (mut first_names, mut last_names) = split_name(&coauthor.display_name);
                if let Some(last) = coauthor.last_name.as_deref().map(str::trim)
                    && !last.is_empty()
                {
                    // Without an explicit first name, whatever precedes the last name in the
                    // display name is the best guess; otherwise keep what `split_name` found.
                    let explicit_first = coauthor
                        .first_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|f| !f.is_empty())
                        .map(str::to_string);
                    let derived_first = coauthor
                        .display_name
                        .trim()
                        .strip_suffix(last)
                        .map(str::trim)
                        .filter(|f| !f.is_empty())
                        .map(str::to_string);
                    first_names = explicit_first.or(derived_first).or(first_names);
                    last_names = last.to_string();
                }
                // The coauthors endpoint usually has no (or only the default) biography, the
                // translated ones are only available on the user itself.
                let mut bios = Vec::new();
                let mut ids = WpAuthorIds::default();
                if let Some(id) = coauthor.id
                    && let Ok(user) = api.get_user(id).await
                    && user.name.trim().to_lowercase()
                        == coauthor.display_name.trim().to_lowercase()
                {
                    bios = user.biographies();
                    ids = user.identifiers();
                }
                if bios.is_empty()
                    && let Some(description) = coauthor.description.filter(|d| !d.trim().is_empty())
                {
                    bios.push(WpBio {
                        lang: None,
                        html: description,
                    });
                }
                authors.push(
                    self.wp_author_to_person(
                        project_id,
                        &coauthor.display_name,
                        first_names,
                        last_names,
                        bios,
                        ids,
                        &mut new_persons,
                    )
                    .await,
                );
            }
        }

        debug!("Resolved authors: {:?}", authors);

        ResolvedAuthors {
            authors,
            persons: new_persons,
        }
    }

    /// Turns a WordPress author into a person. With a `project_id` it is stored scoped to that
    /// project (reusing an existing person of the project with the same name); otherwise it is
    /// pushed to `new_persons`. Falls back to a free-text name if that isn't possible.
    async fn wp_author_to_person(
        &self,
        project_id: Option<uuid::Uuid>,
        display_name: &str,
        first_names: Option<String>,
        last_names: String,
        wp_bios: Vec<WpBio>,
        ids: WpAuthorIds,
        new_persons: &mut Vec<Person>,
    ) -> PersonUuidOrString {
        let fallback = || PersonUuidOrString::NameString(display_name.to_string());
        if last_names.is_empty() {
            return fallback();
        }

        let mut bios: Vec<Biography> = Vec::new();
        for wp_bio in wp_bios {
            let content = html_to_plain_text(&wp_bio.html);
            if content.is_empty() {
                continue;
            }
            let (content, lang) = match wp_bio.lang {
                Some(lang) => (content, Some(lang)),
                None => {
                    detect_language_off_runtime(content, |content| {
                        detect_language_for_text(content)
                    })
                    .await
                }
            };
            bios.push(Biography { lang, content });
        }
        let bios = (!bios.is_empty()).then_some(bios);

        let identifier = |identifier_type, value: Option<String>| {
            value.map(|value| Identifier::new(identifier_type, value, None))
        };
        let mut person = Person {
            id: None,
            first_names,
            last_names,
            orcid: identifier(IdentifierType::ORCID, ids.orcid),
            gnd: identifier(IdentifierType::GND, ids.gnd),
            bios,
            ror: identifier(IdentifierType::ROR, ids.ror),
            scope: None,
        };

        let Some(project_id) = project_id else {
            let id = uuid::Uuid::new_v4();
            person.id = Some(id);
            new_persons.push(person);
            return PersonUuidOrString::PersonUuid(id);
        };

        match self.find_or_create_project_person(project_id, person).await {
            Ok(id) => PersonUuidOrString::PersonUuid(id),
            Err(e) => {
                warn!(
                    "Couldn't create person for wordpress author {}: {:?}",
                    display_name, e
                );
                fallback()
            }
        }
    }

    /// Reuses the person of the project with the same name, or stores `new_person` as a new
    /// person scoped to the project. An existing person keeps what it already has; only missing
    /// biographies and identifiers are filled in from `new_person`.
    async fn find_or_create_project_person(
        &self,
        project_id: uuid::Uuid,
        mut new_person: Person,
    ) -> Result<uuid::Uuid, crate::db::repositories::DbError> {
        let normalize = |s: &str| s.trim().to_lowercase();
        let existing = persons::list_for_project(&self.pool, project_id)
            .await?
            .into_iter()
            .find(|p| {
                normalize(&p.last_names) == normalize(&new_person.last_names)
                    && normalize(p.first_names.as_deref().unwrap_or(""))
                        == normalize(new_person.first_names.as_deref().unwrap_or(""))
            });

        if let Some(existing) = existing
            && let Some(id) = existing.id
        {
            let mut person = persons::get(&self.pool, id).await?;
            let mut changed = false;
            if person.bios.as_ref().is_none_or(|b| b.is_empty()) && new_person.bios.is_some() {
                person.bios = new_person.bios;
                changed = true;
            }
            for (current, imported) in [
                (&mut person.orcid, new_person.orcid),
                (&mut person.gnd, new_person.gnd),
                (&mut person.ror, new_person.ror),
            ] {
                if current.is_none() && imported.is_some() {
                    *current = imported;
                    changed = true;
                }
            }
            if changed {
                persons::update(&self.pool, &person).await?;
            }
            return Ok(id);
        }

        let id = uuid::Uuid::new_v4();
        new_person.id = Some(id);
        new_person.scope = Some(PersonScope::Project(project_id));
        persons::insert(&self.pool, &new_person).await?;
        Ok(id)
    }

    /// Converts a WordPress post into a section and persists it into `project_id`, without
    /// resolving its authors. Test helper around [`Self::build_wp_post`].
    #[cfg(test)]
    async fn import_wp_post(
        &self,
        post: Post,
        destination: impl Into<ImportDestination>,
        endnotes: bool,
        shift_headings_up: bool,
        convert_links: bool,
        imported_authors: Vec<PersonUuidOrString>,
    ) -> Result<(), ImportError> {
        let destination: ImportDestination = destination.into();
        let project_id = destination.project_id;
        let media = MediaStore::for_project(&self.settings, project_id);
        let imported = self
            .build_wp_post(
                post,
                &media,
                endnotes,
                shift_headings_up,
                convert_links,
                imported_authors,
                vec![],
            )
            .await?;
        let destination = self.resolve_destination(destination).await?;
        self.persist_imported(&destination, imported).await
    }

    /// Converts a WordPress post into a section in memory, without persisting it.
    async fn build_wp_post(
        &self,
        post: Post,
        media: &MediaStore,
        endnotes: bool,
        shift_headings_up: bool,
        convert_links: bool,
        imported_authors: Vec<PersonUuidOrString>,
        author_persons: Vec<Person>,
    ) -> Result<ImportedSection, ImportError> {
        let subtitle = post.acf.as_ref().and_then(|acf| acf.subheadline.clone());

        // Prefer the Crossref DOI over the manually entered one.
        let doi = post.acf.as_ref().and_then(|acf| {
            [&acf.crossref_doi, &acf.doi]
                .into_iter()
                .flatten()
                .find(|doi| !doi.trim().is_empty())
        });
        let identifiers: Vec<Identifier> = doi
            .map(|doi| Identifier {
                id: Some(uuid::Uuid::new_v4()),
                name: "DOI".to_string(),
                value: doi.clone(),
                identifier_type: IdentifierType::DOI,
            })
            .into_iter()
            .collect();

        let mut authors = imported_authors;
        if let Some(co_authors) = &post.coauthors {
            for coauthor in co_authors {
                authors.push(PersonUuidOrString::NameString(
                    coauthor.display_name.clone(),
                ));
            }
        }

        authors = dedup_vec(authors);

        let mut custom_fields: HashMap<String, serde_json::Value> = HashMap::new();
        custom_fields.insert("wp_slug".to_string(), serde_json::json!(post.slug));
        custom_fields.insert(
            "wp_categories".to_string(),
            serde_json::json!(post.categories),
        );
        custom_fields.insert("wp_tags".to_string(), serde_json::json!(post.tags));
        if let Some(tags_resolved) = &post.tags_resolved {
            // WordPress html-encodes tag names (e.g. `&amp;`)
            let tags_resolved: Vec<String> = tags_resolved
                .iter()
                .map(|name| html_to_plain_text(name))
                .collect();
            custom_fields.insert(
                "wp_tags_resolved".to_string(),
                serde_json::json!(tags_resolved),
            );
        }
        if let Some(acf) = &post.acf
            && let Ok(acf) = serde_json::to_value(acf)
        {
            custom_fields.insert("wp_acf".to_string(), acf);
        }

        let section = Section {
            id: Some(uuid::Uuid::new_v4()),
            css_classes: vec![],
            sub_sections: vec![],
            content: vec![],
            visible_in_toc: true,
            metadata: SectionMetadata {
                title: post.title.rendered.clone(),
                toc_title_subtitle_override: None,
                subtitle,
                authors,
                editors: vec![],
                web_url: Some(post.link.clone()),
                identifiers,
                published: Some(post.date.date()),
                last_changed: Some(post.modified),
                // Detected from the content blocks in `build_section_from_html`.
                lang: None,
                custom_fields,
            },
        };

        debug!("{:?}", section);

        let mut imported = self
            .build_section_from_html(
                section,
                post.content.rendered.clone(),
                media,
                extract_wp_footnotes,
                endnotes,
                shift_headings_up,
                convert_links,
            )
            .await?;
        imported.persons = author_persons;
        Ok(imported)
    }

    async fn get_wp_post_by_link(
        &self,
        slug: String,
        api: &WordpressAPI,
    ) -> Result<Post, ImportError> {
        let response = api
            .get_posts(
                WordpressAPIContext::default(),
                None,
                None,
                None,
                None,
                None,
                Some(slug.to_string()),
                None,
                None,
                None,
            )
            .await?;
        let mut posts = match response.data {
            PostDataType::FullPosts(posts) => posts,
            _ => {
                return Err(ImportError::WordPressApiError(
                    WordpressAPIError::InvalidURL,
                ));
            }
        };
        for post in posts.iter_mut() {
            api.enrich_post(post).await;
        }

        if posts.len() != 1 {
            return Err(ImportError::WordPressApiError(WordpressAPIError::NotFound));
        }
        Ok(posts.pop().unwrap())
    }

    async fn convert_file(
        &self,
        file_path: &str,
        content_type: &ContentType,
        destination: &ResolvedDestination,
        endnotes: bool,
        shift_headings_up: bool,
        convert_links: bool,
    ) -> Result<(), ImportError> {
        let mut file = match tokio::fs::File::open(file_path).await {
            Ok(file) => file,
            Err(e) => {
                warn!("Couldn't open file to import: {}", e);
                return Err(ImportError::InvalidFile);
            }
        };

        let file_content = match content_type.to_string().as_str() {
            "text/x-tex" | "application/x-tex" => {
                debug!("Processing LaTeX file");
                let mut latex = String::new();
                if let Err(e) = file.read_to_string(&mut latex).await {
                    warn!("Couldn't read file to import: {}", e);
                    return Err(ImportError::InvalidFile);
                }
                let (latex, marks) = preprocess::latex(latex);
                let html = self
                    .convert_with_pandoc(InputKind::Pipe(latex), InputFormat::Latex)
                    .await?;
                postprocess::latex(html, marks)
            }
            other => {
                let input_format = match other {
                    "application/vnd.oasis.opendocument.text" => {
                        InputFormat::Other("ODT".to_string())
                    }
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
                        InputFormat::Docx
                    }
                    "application/msword" => InputFormat::Other("DOC".to_string()),
                    "application/epub+zip" => InputFormat::Epub,
                    "application/rtf" => InputFormat::Rtf,
                    "text/markdown" | "text/x-markdown" => InputFormat::Markdown,
                    "text/html" => InputFormat::Html,
                    _ => {
                        warn!("Unsupported file type: {}", content_type);
                        return Err(ImportError::UnsupportedFileType);
                    }
                };
                debug!("Processing {} file", other);
                self.convert_with_pandoc(
                    InputKind::Files(vec![PathBuf::from(file_path)]),
                    input_format,
                )
                .await?
            }
        };

        self.import_html_from_pandoc(
            file_content,
            destination,
            endnotes,
            shift_headings_up,
            convert_links,
        )
        .await
    }

    async fn convert_with_pandoc(
        &self,
        input: InputKind,
        input_format: InputFormat,
    ) -> Result<String, ImportError> {
        let task = spawn_blocking({
            move || {
                let mut pandoc = pandoc::new();

                pandoc.set_input(input);
                pandoc.set_input_format(input_format, vec![]);
                pandoc.set_output_format(OutputFormat::Html5, vec![]);
                pandoc.set_output(OutputKind::Pipe);
                pandoc.execute()
            }
        })
        .await;

        match task {
            Ok(Ok(PandocOutput::ToBuffer(html))) => Ok(html),
            Ok(Ok(PandocOutput::ToFile(_) | PandocOutput::ToBufferRaw(_))) => {
                Err(ImportError::PandocError)
            }
            Ok(Err(e)) => {
                warn!("Couldn't convert import file with pandoc: {}", e);
                Err(ImportError::PandocError)
            }
            Err(e) => {
                warn!("Couldn't run pandoc: {}", e);
                Err(ImportError::PandocError)
            }
        }
    }

    /// Sanitizes WordPress-flavored HTML into editor content blocks, sets the section's
    /// content and detected language, then persists the resulting `section` as a new
    /// section of `project_id` in the database.
    ///
    /// Downloads referenced media and resolves external links into citations before
    /// building the final blocks (see [`Self::build_section_from_html`]).
    ///
    /// # Errors
    /// Returns [`ImportError::HtmlConversionFailed`] if the input can't be parsed, or
    /// [`ImportError::DatabaseError`] if persisting the section fails.
    #[cfg(test)]
    async fn import_html_from_wp(
        &self,
        section: Section,
        input: String,
        destination: impl Into<ImportDestination>,
        endnotes: bool,
        shift_headings: bool,
        convert_links: bool,
    ) -> Result<(), ImportError> {
        let destination: ImportDestination = destination.into();
        let project_id = destination.project_id;
        let media = MediaStore::for_project(&self.settings, project_id);
        let imported = self
            .build_section_from_html(
                section,
                input,
                &media,
                extract_wp_footnotes,
                endnotes,
                shift_headings,
                convert_links,
            )
            .await?;
        debug!("Saving imported section");
        let destination = self.resolve_destination(destination).await?;
        self.persist_imported(&destination, imported).await
    }

    /// Sanitizes HTML into editor content blocks of `section` and returns it together with the
    /// cited bibliography entries, without persisting anything. Media is downloaded into
    /// `media`; `extract_footnotes` recognizes the footnote dialect of the HTML source.
    async fn build_section_from_html(
        &self,
        mut section: Section,
        input: String,
        media: &MediaStore,
        extract_footnotes: FootnoteExtractor,
        endnotes: bool,
        shift_headings: bool,
        convert_links: bool,
    ) -> Result<ImportedSection, ImportError> {
        debug!("Importing html");

        // Phase 1 (sync): parse and collect the URLs that need asynchronous work (images/media to download). The
        // html5ever handles are `Rc`-based (`!Send`) and must not be held across an `.await`,
        // so every handle access happens inside a scope that drops the handles before an await.
        let (media_srcs, hrefs) = {
            let dom = parse_dom(&input);
            let top_nodes = top_level_nodes(&dom);
            if top_nodes.is_empty() && !input.trim().is_empty() {
                error!("Couldn't parse html from import: no parseable nodes");
                return Err(ImportError::HtmlConversionFailed);
            }
            let mut media = Vec::new();
            collect_media_srcs(&top_nodes, &mut media);
            let mut hrefs = Vec::new();
            if convert_links {
                collect_convertible_hrefs(&top_nodes, &mut hrefs);
            }
            (dedup_vec(media), dedup_vec(hrefs))
        };

        // Phase 2 (async): download external media and resolve links into citations. Works
        // only on owned `String`s, so no non-Send handles are alive across the awaits.
        let media_map = self.download_all_media(&media_srcs, media).await;
        let (link_map, bib_entries) = self.resolve_all_links(&hrefs).await;

        // Phase 3 (sync): re-parse and build the content blocks using the precomputed maps.
        let blocks = {
            let dom = parse_dom(&input);
            let top_nodes = top_level_nodes(&dom);
            let footnotes = extract_footnotes(&top_nodes, &link_map, &media_map);

            let mut blocks: Vec<NewContentBlock> = vec![];
            for node in &top_nodes {
                blocks.extend(node_to_blocks(
                    &section,
                    node,
                    &footnotes,
                    endnotes,
                    shift_headings,
                    &link_map,
                    &media_map,
                ));
            }
            blocks
        };

        let (blocks, lang) =
            detect_language_off_runtime(blocks, |blocks| detect_language_for_blocks(blocks)).await;
        section.metadata.lang = lang;

        debug!("Converting contentblocks to yrs.");
        let doc = convert_contentblocks_to_yrs(blocks);
        section.content = doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());

        Ok(ImportedSection {
            section,
            bib_entries,
            persons: vec![],
        })
    }

    /// Sanitizes pandoc-produced HTML into editor content blocks, builds a new `Section`
    /// from them, and persists it as a new section of `project_id` in the database.
    ///
    /// # Errors
    /// Returns [`ImportError::HtmlConversionFailed`] if `input` looks like a full HTML
    /// document or can't be parsed, or [`ImportError::DatabaseError`] if persisting the
    /// section fails.
    async fn import_html_from_pandoc(
        &self,
        input: String,
        destination: &ResolvedDestination,
        endnotes: bool,
        shift_headings: bool,
        convert_links: bool,
    ) -> Result<(), ImportError> {
        let project_id = destination.project_id;
        // Reject full HTML documents; pandoc is expected to emit a fragment.
        if looks_like_document(&input) {
            return Err(ImportError::HtmlConversionFailed);
        }
        // the first heading names the section (the dom is dropped before the awaits below)
        let title = {
            let dom = parse_dom(&input);
            find_descendant(&dom.document, &|tag| {
                matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
            })
            .map(|heading| {
                let mut text = String::new();
                collect_text(&heading, &mut text);
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            })
        }
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Imported Section".to_string());

        let section = Section {
            id: Some(uuid::Uuid::new_v4()),
            css_classes: vec![],
            sub_sections: vec![],
            content: vec![],
            visible_in_toc: true,
            metadata: SectionMetadata {
                title,
                toc_title_subtitle_override: None,
                subtitle: None,
                authors: vec![],
                editors: vec![],
                web_url: None,
                identifiers: vec![],
                published: None,
                last_changed: None,
                lang: None,
                custom_fields: HashMap::new(),
            },
        };

        let media = MediaStore::for_project(&self.settings, project_id);
        let imported = self
            .build_section_from_html(
                section,
                input,
                &media,
                extract_pandoc_footnotes,
                endnotes,
                shift_headings,
                convert_links,
            )
            .await?;
        self.persist_imported(destination, imported).await
    }

    /// Downloads all referenced external media into the project's uploads directory.
    ///
    /// Returns a map from the original `src` URL to `(api_url, filename)` for every file that
    /// was downloaded successfully. Downloads are best-effort: a failure just leaves the entry
    /// out of the map, and callers fall back to the original external URL.
    async fn download_all_media(
        &self,
        srcs: &[String],
        media: &MediaStore,
    ) -> HashMap<String, (String, String)> {
        use futures::StreamExt;

        let mut map = HashMap::new();
        if srcs.is_empty() {
            return map;
        }

        // Download concurrently (bounded), rather than serializing every network round-trip.
        // Owned `String`s are moved into each task so the futures don't borrow `srcs`.
        let results: Vec<(String, Option<(String, String)>)> = futures::stream::iter(srcs.to_vec())
            .map(|src| async move {
                let local = self.download_media(&src, media).await;
                (src, local)
            })
            .buffer_unordered(8)
            .collect()
            .await;

        for (src, result) in results {
            match result {
                Some(local) => {
                    map.insert(src, local);
                }
                None => warn!("Couldn't download media from {}", src),
            }
        }
        map
    }

    /// Downloads a single media file into `media.dir`.
    ///
    /// Returns `(api_url, filename)` on success, where `api_url` is the URL (below
    /// `media.url_prefix`) used to reference the stored file.
    async fn download_media(&self, url: &str, media: &MediaStore) -> Option<(String, String)> {
        let response = http_client()
            .get(url)
            .timeout(std::time::Duration::from_secs(
                self.settings.import_media_download_timeout,
            ))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = response.bytes().await.ok()?;
        let filename = format!("{}{}", uuid::Uuid::new_v4(), extension_from_url(url));
        if let Err(e) = tokio::fs::create_dir_all(&media.dir).await {
            warn!("Couldn't create uploads directory {:?}: {}", media.dir, e);
            return None;
        }
        let path = media.dir.join(&filename);
        if let Err(e) = tokio::fs::write(&path, &bytes).await {
            warn!("Couldn't write media file {:?}: {}", path, e);
            return None;
        }
        Some((format!("{}/{}", media.url_prefix, filename), filename))
    }

    /// Resolves every collected link into a citation replacement (when the Zotero translation
    /// server recognizes it).
    ///
    /// Returns the map from link to `<citation>` replacement, and the bibliography entries
    /// (including parents) those citations refer to.
    async fn resolve_all_links(
        &self,
        hrefs: &[String],
    ) -> (HashMap<String, String>, Vec<BibEntryV3>) {
        use futures::StreamExt;

        let mut map = HashMap::new();
        let mut bib_entries = vec![];
        if hrefs.is_empty() {
            return (map, bib_entries);
        }

        // Resolve links concurrently (bounded), so the translation round-trips overlap.
        let results: Vec<(String, Option<(String, Vec<BibEntryV3>)>)> =
            futures::stream::iter(hrefs.to_vec())
                .map(|href| async move {
                    let citation = self.convert_link_to_citation(&href).await;
                    (href, citation)
                })
                .buffer_unordered(8)
                .collect()
                .await;

        for (href, citation) in results {
            if let Some((citation, entries)) = citation {
                map.insert(href, citation);
                bib_entries.extend(entries);
            }
        }
        (map, bib_entries)
    }

    /// Tries to convert a single external link into a citation by resolving it via the Zotero
    /// translation server. On success a `<citation>` replacement string is returned together
    /// with the referenced bibliography entries (and their parents).
    async fn convert_link_to_citation(&self, href: &str) -> Option<(String, Vec<BibEntryV3>)> {
        let entries = link_converter::get_translation(href, &self.settings).await?;
        let main_entry = entries.first()?;
        let main_key = main_entry.key().to_string();
        let by_key = Self::collect_bib_entries_with_parents(entries);
        let (uuid_map, converted_entries) = Self::convert_bib_entries(&by_key);
        let main_uuid = *uuid_map.get(&main_key)?;

        Some((
            format!("<citation data-key=\"{}\">C</citation>", main_uuid),
            converted_entries,
        ))
    }

    /// Parses a BibLaTeX file and inserts its entries (and any parent entries they
    /// reference) into `project_id`'s bibliography, generating a fresh UUID for each entry.
    ///
    /// # Errors
    /// Returns [`ImportError::BibFileInvalid`] if the file can't be read or parsed,
    /// [`ImportError::ProjectNotFound`] if `project_id` doesn't exist, or
    /// [`ImportError::DatabaseError`] if inserting an entry fails.
    async fn import_bib_entries(
        &self,
        project_id: uuid::Uuid,
        bib_file_path: &str,
    ) -> Result<(), ImportError> {
        let mut bib_file_content = String::new();
        let mut bib_file = match tokio::fs::File::open(bib_file_path).await {
            Ok(bib_file) => bib_file,
            Err(e) => {
                warn!("Error opening bib file {}: {}", bib_file_path, e);
                return Err(ImportError::BibFileInvalid);
            }
        };
        if let Err(e) = bib_file.read_to_string(&mut bib_file_content).await {
            warn!("Error reading bib file: {}", e);
            return Err(ImportError::BibFileInvalid);
        }

        debug!("Bib File Content: {:?}", bib_file_content);

        let bib = match io::from_biblatex_str(&bib_file_content) {
            Ok(bib) => bib,
            Err(e) => {
                warn!(
                    "Error parsing bib file: {}",
                    e.iter()
                        .map(|e| e.to_string())
                        .collect::<Vec<String>>()
                        .join(", ")
                );
                return Err(ImportError::BibFileInvalid);
            }
        };

        debug!("Parsed Bib Entries: {:?}", bib);

        if !projects::exists(&self.pool, project_id)
            .await
            .unwrap_or(false)
        {
            return Err(ImportError::ProjectNotFound);
        }

        // We need stable UUIDs for bib entries and their parents.
        // Recursively collect all entries + their parents.
        let by_key = Self::collect_bib_entries_with_parents(bib.iter().cloned());

        let (uuid_map, converted_entries) = Self::convert_bib_entries(&by_key);
        debug!("Generated UUID Map: {:?}", uuid_map);

        for converted in converted_entries {
            debug!("Converted Entry: {:?}", converted);

            bibliography::insert(
                &self.pool,
                project_id,
                &BibEntryOrFolder::BibEntry(converted),
            )
            .await?;
        }

        Ok(())
    }
}

/// Returns the bare host (optionally with port) of `host`, which may be given with a protocol
/// and trailing slash. Returns None if it doesn't look like a valid host.
fn normalize_host(host: &str) -> Option<String> {
    let host = host.trim();
    let host = host
        .strip_prefix("https://")
        .or_else(|| host.strip_prefix("http://"))
        .unwrap_or(host)
        .trim_end_matches('/');
    let valid = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    valid.then(|| host.to_string())
}

/// HTML parsing, sanitization and serialization helpers built on top of
/// `html5ever`/`markup5ever_rcdom`.
///
/// The importer walks the parsed `RcDom` handles directly. Because those handles are
/// `Rc`-based (and therefore `!Send`), they are only ever touched from synchronous code; any
/// asynchronous work (media downloads, link resolution) runs separately on owned data.
/// Serialization is sanitizing:
/// - `<script>`/`<style>` and similar elements are dropped together with their content.
/// - Embedded content, forms and interactive elements are reduced to their plain text.
/// - Unsupported inline wrappers (e.g. `<span>`, `<font>`) are unwrapped, keeping their text
///   (this is what the editor expects — it would otherwise drop the tag *and* its content).
/// - Only a small allowlist of standard attributes survives; `data-*`, `on*` and other
///   non-standard attributes are stripped.

/// Context threaded through the synchronous serialization functions.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    /// Extracted footnotes keyed by their reference id, used to inline note spans.
    footnotes: Option<&'a HashMap<String, String>>,
    /// Whether footnotes should be rendered as endnotes.
    endnotes: bool,
    /// Map from an external link URL to its `<citation>` replacement.
    link_map: &'a HashMap<String, String>,
    /// Map from an external media `src` to its downloaded `(api_url, filename)`, used to
    /// rewrite inline `<img>`/media sources to the project-internal URL.
    media_map: &'a HashMap<String, (String, String)>,
    /// When true, block/table structure is preserved (used for `Raw` blocks); otherwise only
    /// inline formatting is kept (used for paragraph/heading/quote/list text).
    keep_structural: bool,
}

/// Parses `input` as an HTML fragment in `<body>` context. Parsing an in-memory string never
/// fails.
///
/// The returned [`RcDom`] must be kept alive for as long as its handles are used: rcdom nodes
/// empty their descendants' child lists on drop, so extracting handles and then dropping the
/// dom would leave those handles childless.
fn parse_dom(input: &str) -> RcDom {
    let context = QualName::new(None, ns!(html), local_name!("body"));
    parse_fragment(
        RcDom::default(),
        ParseOpts::default(),
        context,
        Vec::<Attribute>::new(),
        false,
    )
    .from_utf8()
    .read_from(&mut input.as_bytes())
    .expect("reading from an in-memory byte slice cannot fail")
}

/// Returns the top-level content handles of a fragment parsed with [`parse_dom`].
///
/// `parse_fragment` wraps the fragment nodes in a synthetic `<html>` root; the actual content
/// nodes are that root's children.
fn top_level_nodes(dom: &RcDom) -> Vec<Handle> {
    match dom.document.children.borrow().first() {
        Some(root) => root.children.borrow().iter().cloned().collect(),
        None => Vec::new(),
    }
}

/// Case-insensitive ASCII prefix check without allocating.
fn starts_with_ci(s: &str, prefix: &str) -> bool {
    let bytes = s.as_bytes();
    let prefix = prefix.as_bytes();
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Whether the input looks like a full HTML document rather than a fragment (a leading BOM,
/// whitespace and comments are skipped first).
fn looks_like_document(input: &str) -> bool {
    let mut s = input.trim_start_matches('\u{feff}').trim_start();
    while let Some(rest) = s.strip_prefix("<!--") {
        match rest.find("-->") {
            Some(end) => s = rest[end + 3..].trim_start(),
            None => break,
        }
    }
    starts_with_ci(s, "<!doctype") || starts_with_ci(s, "<html") || starts_with_ci(s, "<?xml")
}

/// Lowercased local name of an element handle, or `None` for non-elements.
fn tag_name(handle: &Handle) -> Option<String> {
    match &handle.data {
        NodeData::Element { name, .. } => Some(name.local.as_ref().to_ascii_lowercase()),
        _ => None,
    }
}

/// Value of `attr_name` on an element handle, if present.
fn attr_value(handle: &Handle, attr_name: &str) -> Option<String> {
    if let NodeData::Element { attrs, .. } = &handle.data {
        for attr in attrs.borrow().iter() {
            if attr.name.local.as_ref().eq_ignore_ascii_case(attr_name) {
                return Some(attr.value.to_string());
            }
        }
    }
    None
}

/// Class list of an element handle.
fn class_list(handle: &Handle) -> Vec<String> {
    attr_value(handle, "class")
        .map(|c| c.split_whitespace().map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

/// All child handles of a node.
fn children(handle: &Handle) -> Vec<Handle> {
    handle.children.borrow().iter().cloned().collect()
}

/// Element child handles only (skips text and comments).
fn element_children(handle: &Handle) -> Vec<Handle> {
    handle
        .children
        .borrow()
        .iter()
        .filter(|c| matches!(c.data, NodeData::Element { .. }))
        .cloned()
        .collect()
}

/// Depth-first search for the first descendant element whose (lowercase) tag name matches.
fn find_descendant(handle: &Handle, matches: &dyn Fn(&str) -> bool) -> Option<Handle> {
    for child in handle.children.borrow().iter() {
        if tag_name(child).as_deref().is_some_and(matches) {
            return Some(child.clone());
        }
        if let Some(found) = find_descendant(child, matches) {
            return Some(found);
        }
    }
    None
}

/// Collects all text within a subtree.
fn collect_text(handle: &Handle, out: &mut String) {
    match &handle.data {
        NodeData::Text { contents } => out.push_str(&contents.borrow()),
        NodeData::Element { .. } => {
            for child in handle.children.borrow().iter() {
                collect_text(child, out);
            }
        }
        _ => {}
    }
}

/// Whether `url` is an absolute http(s) URL.
fn is_http_url(url: &str) -> bool {
    let url = url.trim_start();
    starts_with_ci(url, "http://") || starts_with_ci(url, "https://")
}

/// Best-effort filename (with extension) derived from a URL. Used as a fallback when a media
/// file could not be downloaded.
fn derive_filename(src: &str) -> String {
    let path = src.split(['?', '#']).next().unwrap_or(src);
    path.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("file")
        .to_string()
}

/// File extension (including the leading dot) derived from a URL, or an empty string.
fn extension_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let file = path.rsplit('/').next().unwrap_or("");
    match file.rsplit_once('.') {
        Some((_, ext))
            if !ext.is_empty()
                && ext.len() <= 5
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            format!(".{}", ext.to_ascii_lowercase())
        }
        _ => String::new(),
    }
}

/// Single-pass HTML escaping matching html5ever's serializer (see
/// `html5ever::serialize`'s `write_escaped`). Pass `attr_mode = true` for a
/// double-quoted attribute value (additionally escapes `"`) and `false` for
/// text content; `>` is escaped in both modes so the output is safe
/// regardless of the surrounding context.
pub(crate) fn escape_html(s: &str, attr_mode: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            '"' if attr_mode => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// Elements dropped entirely (tag and all descendants).
fn is_dropped_element(name: &str) -> bool {
    matches!(
        name,
        "script" | "style" | "noscript" | "template" | "head" | "title" | "meta" | "base"
    )
}

/// Embedded content, forms and interactive elements: replaced by their plain text content.
fn is_text_only_element(name: &str) -> bool {
    matches!(
        name,
        // Embedded content
        "iframe"
            | "embed"
            | "object"
            | "param"
            | "picture"
            | "source"
            | "video"
            | "audio"
            | "track"
            | "map"
            | "area"
            | "canvas"
            | "svg"
            | "math"
            | "applet"
            // Forms & form elements
            | "form"
            | "input"
            | "textarea"
            | "select"
            | "option"
            | "optgroup"
            | "button"
            | "label"
            | "fieldset"
            | "legend"
            | "datalist"
            | "output"
            | "progress"
            | "meter"
            // Interactive elements
            | "details"
            | "summary"
            | "dialog"
            | "menu"
    )
}

/// Inline formatting elements kept as-is (after attribute filtering).
fn is_kept_inline_element(name: &str) -> bool {
    matches!(
        name,
        "a" | "b"
            | "strong"
            | "i"
            | "em"
            | "u"
            | "s"
            | "strike"
            | "del"
            | "ins"
            | "mark"
            | "sup"
            | "sub"
            | "small"
            | "code"
            | "br"
            | "wbr"
            | "q"
            | "abbr"
            | "cite"
            | "kbd"
            | "samp"
            | "var"
            | "time"
            | "bdi"
            | "bdo"
            | "ruby"
            | "rt"
            | "rp"
            | "img"
    )
}

/// Block/structural elements kept when serializing `Raw` blocks.
fn is_kept_block_element(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "aside"
            | "nav"
            | "main"
            | "figure"
            | "figcaption"
            | "blockquote"
            | "pre"
            | "hr"
            | "address"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "caption"
            | "colgroup"
            | "col"
    )
}

/// Whether an element participates in inline flow (used for whitespace-significance).
fn is_inline_element(name: &str) -> bool {
    // Text-only elements (button, iframe, …) are unwrapped to inline text, so whitespace
    // separating them from adjacent inline content is significant and must be preserved.
    is_kept_inline_element(name)
        || is_text_only_element(name)
        || matches!(name, "span" | "font" | "big" | "tt" | "nobr" | "acronym")
}

/// HTML void elements (serialized without a closing tag).
fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "br" | "wbr"
            | "hr"
            | "img"
            | "col"
            | "area"
            | "source"
            | "track"
            | "embed"
            | "param"
            | "input"
            | "meta"
            | "link"
    )
}

/// Standard attributes allowed to survive sanitization (never `data-*`/`on*`/non-standard).
fn is_allowed_attribute(name: &str) -> bool {
    matches!(
        name,
        "href"
            | "src"
            | "alt"
            | "title"
            | "lang"
            | "dir"
            | "datetime"
            | "cite"
            | "colspan"
            | "rowspan"
            | "scope"
            | "headers"
            | "span"
            | "start"
            | "reversed"
            | "type"
            | "value"
            | "width"
            | "height"
    )
}

/// Serializes the allowed attributes of an element handle. A `src` that was downloaded is
/// rewritten to the project-internal URL so inline media points at the stored copy.
fn serialize_attrs(handle: &Handle, ctx: &Ctx) -> String {
    let mut out = String::new();
    if let NodeData::Element { attrs, .. } = &handle.data {
        for attr in attrs.borrow().iter() {
            let name = attr.name.local.as_ref().to_ascii_lowercase();
            if !is_allowed_attribute(&name) {
                continue;
            }
            let raw = attr.value.to_string();
            if matches!(name.as_str(), "href" | "src" | "cite") && !is_safe_url(&raw) {
                continue;
            }
            let value = if name == "src" {
                ctx.media_map
                    .get(&raw)
                    .map(|(url, _)| url.clone())
                    .unwrap_or(raw)
            } else {
                raw
            };
            out.push_str(&format!(" {}=\"{}\"", name, escape_html(&value, true)));
        }
    }
    out
}

/// Whether a URL can't run script: `javascript:`/`vbscript:` URLs and `data:` URLs other than
/// images are refused. Browsers ignore ASCII whitespace and control characters in the scheme.
fn is_safe_url(url: &str) -> bool {
    let url: String = url
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .take(16)
        .collect::<String>()
        .to_ascii_lowercase();
    !(url.starts_with("javascript:")
        || url.starts_with("vbscript:")
        || (url.starts_with("data:") && !url.starts_with("data:image/")))
}

/// Sanitizes the HTML of a text field with `html` (see `FieldType::Text`) like imported HTML:
/// scripts, event handlers, unknown attributes and unsafe URLs are removed, formatting and block
/// structure kept. Sanitizing sanitized HTML doesn't change it.
pub fn sanitize_html(html: &str) -> String {
    let dom = parse_dom(html);
    let (link_map, media_map) = (HashMap::new(), HashMap::new());
    let ctx = Ctx {
        footnotes: None,
        endnotes: false,
        link_map: &link_map,
        media_map: &media_map,
        keep_structural: true,
    };
    // the synthetic `<html>` root of the fragment, see [`top_level_nodes`]
    let root = dom.document.children.borrow().first().cloned();
    root.map(|root| serialize_children(&root, &ctx))
        .unwrap_or_default()
}

/// Whether the nearest non-whitespace sibling in the given direction is inline (so that
/// whitespace between it and the current node is significant).
fn neighbor_is_inline(kids: &[Handle], index: usize, forward: bool) -> bool {
    let indices: Vec<usize> = if forward {
        ((index + 1)..kids.len()).collect()
    } else {
        (0..index).rev().collect()
    };
    for j in indices {
        match &kids[j].data {
            NodeData::Text { contents } => {
                if contents.borrow().trim().is_empty() {
                    continue;
                }
                return true;
            }
            NodeData::Element { .. } => {
                return tag_name(&kids[j])
                    .map(|t| is_inline_element(&t))
                    .unwrap_or(false);
            }
            _ => continue,
        }
    }
    false
}

/// Serializes the children of a node, preserving whitespace that separates inline content.
fn serialize_children(node: &Handle, ctx: &Ctx) -> String {
    let kids: Vec<Handle> = node.children.borrow().iter().cloned().collect();
    let mut out = String::new();
    for (i, kid) in kids.iter().enumerate() {
        match &kid.data {
            NodeData::Text { contents } => {
                let text = contents.borrow().to_string();
                if text.trim().is_empty() {
                    if neighbor_is_inline(&kids, i, false) && neighbor_is_inline(&kids, i, true) {
                        out.push(' ');
                    }
                } else {
                    out.push_str(&escape_html(&text, false));
                }
            }
            NodeData::Element { .. } => out.push_str(&serialize_node(kid, ctx)),
            _ => {}
        }
    }
    out
}

/// Serializes a single element handle to sanitized HTML.
fn serialize_node(node: &Handle, ctx: &Ctx) -> String {
    let tag = match tag_name(node) {
        Some(tag) => tag,
        None => {
            if let NodeData::Text { contents } = &node.data {
                return escape_html(&contents.borrow(), false);
            }
            return String::new();
        }
    };

    // Footnote references and link-to-citation conversion for `<a>`.
    if tag == "a" {
        if let Some(replacement) = footnote_replacement(node, ctx) {
            return replacement;
        }
        if attr_value(node, "role").as_deref() == Some("doc-backlink") {
            return String::new();
        }
        if let Some(href) = attr_value(node, "href") {
            if let Some(citation) = ctx.link_map.get(&href) {
                return citation.clone();
            }
        }
    }

    if is_dropped_element(&tag) {
        return String::new();
    }
    if is_text_only_element(&tag) {
        let mut text = String::new();
        collect_text(node, &mut text);
        return escape_html(&text, false);
    }

    let inner = serialize_children(node, ctx);
    let keep = is_kept_inline_element(&tag) || (ctx.keep_structural && is_kept_block_element(&tag));
    if keep {
        let attrs = serialize_attrs(node, ctx);
        if is_void_element(&tag) {
            format!("<{}{}>", tag, attrs)
        } else {
            format!("<{}{}>{}</{}>", tag, attrs, inner, tag)
        }
    } else {
        // Unsupported wrapper (e.g. <span>): unwrap, keeping the text/children.
        inner
    }
}

/// Detects a footnote reference `<a>` and returns the inline note-span replacement.
fn footnote_replacement(a_node: &Handle, ctx: &Ctx) -> Option<String> {
    let footnotes = ctx.footnotes?;
    let sup = element_children(a_node).into_iter().next()?;
    if tag_name(&sup).as_deref() != Some("sup") {
        return None;
    }

    // Pandoc: <a role="doc-noteref"><sup>N</sup></a>
    if attr_value(a_node, "role").as_deref() == Some("doc-noteref") {
        let mut num = String::new();
        collect_text(&sup, &mut num);
        if let Some(content) = footnotes.get(&format!("fn{}", num.trim())) {
            return Some(note_span(content, ctx.endnotes));
        }
    }

    // WordPress footnote plugin:
    // <a><sup class="footnote_plugin_tooltip_text" id="footnote_tooltip_N">N</sup></a>
    if class_list(&sup)
        .iter()
        .any(|c| c == "footnote_plugin_tooltip_text")
    {
        if let Some(id) = attr_value(&sup, "id") {
            let footnote_id = id.replace("tooltip", "reference");
            if let Some(content) = footnotes.get(&footnote_id) {
                return Some(note_span(content, ctx.endnotes));
            }
        }
    }
    None
}

/// Builds the inline `<span class="note">` used to represent a footnote/endnote.
fn note_span(footnote_html: &str, endnotes: bool) -> String {
    let content = footnote_html.replace('"', "'");
    let note_type = if endnotes { "endnote" } else { "footnote" };
    format!(
        "<span class=\"note\" note-type=\"{}\" note-content=\"{}\">N</span>",
        note_type, content
    )
}

/// Collects the http(s) `src` URLs of all media elements in a subtree.
fn collect_media_srcs(nodes: &[Handle], out: &mut Vec<String>) {
    for node in nodes {
        if let Some(tag) = tag_name(node) {
            if matches!(tag.as_str(), "img" | "video" | "audio" | "source") {
                if let Some(src) = attr_value(node, "src") {
                    if is_http_url(&src) {
                        out.push(src);
                    }
                }
            }
        }
        collect_media_srcs(&children(node), out);
    }
}

/// Collects the http(s) `href`s of all `<a>` elements in a subtree.
fn collect_convertible_hrefs(nodes: &[Handle], out: &mut Vec<String>) {
    for node in nodes {
        if tag_name(node).as_deref() == Some("a") {
            if let Some(href) = attr_value(node, "href") {
                if is_http_url(&href) {
                    out.push(href);
                }
            }
        }
        collect_convertible_hrefs(&children(node), out);
    }
}

/// Collects a source's footnote bodies keyed by footnote id (see [`extract_wp_footnotes`] and
/// [`extract_pandoc_footnotes`]).
type FootnoteExtractor = fn(
    &[Handle],
    &HashMap<String, String>,
    &HashMap<String, (String, String)>,
) -> HashMap<String, String>;

/// Extracts WordPress footnote-plugin footnotes into a map keyed by reference id.
fn extract_wp_footnotes(
    top: &[Handle],
    link_map: &HashMap<String, String>,
    media_map: &HashMap<String, (String, String)>,
) -> HashMap<String, String> {
    let ctx = Ctx {
        footnotes: None,
        endnotes: false,
        link_map,
        media_map,
        keep_structural: false,
    };
    let mut footnotes = HashMap::new();

    let Some(container) = top.iter().find(|n| {
        class_list(n)
            .iter()
            .any(|c| c == "footnotes_reference_container")
    }) else {
        return footnotes;
    };
    let container_children = element_children(container);
    let Some(inner) = container_children.get(1) else {
        return footnotes;
    };
    let Some(table) = element_children(inner).into_iter().next() else {
        return footnotes;
    };
    if tag_name(&table).as_deref() != Some("table") {
        return footnotes;
    }
    let table_children = element_children(&table);
    let Some(tbody) = table_children.get(1) else {
        return footnotes;
    };
    if tag_name(tbody).as_deref() != Some("tbody") {
        return footnotes;
    }

    for tr in element_children(tbody) {
        let cells = element_children(&tr);
        let Some(th) = cells.first() else { continue };
        let Some(anchor) = element_children(th).into_iter().next() else {
            continue;
        };
        if !class_list(&anchor).iter().any(|c| c == "footnote_backlink") {
            continue;
        }
        let Some(id) = attr_value(&anchor, "id") else {
            continue;
        };
        let Some(td) = cells.get(1) else { continue };
        if !class_list(td).iter().any(|c| c == "footnote_plugin_text") {
            continue;
        }
        // Preserve the inner HTML of the cell, not the `<td>` wrapper.
        footnotes.insert(id, serialize_children(td, &ctx));
    }
    footnotes
}

/// Extracts pandoc footnotes (`<section id="footnotes"><ol><li id="fnN">...`) into a map.
fn extract_pandoc_footnotes(
    top: &[Handle],
    link_map: &HashMap<String, String>,
    media_map: &HashMap<String, (String, String)>,
) -> HashMap<String, String> {
    let ctx = Ctx {
        footnotes: None,
        endnotes: false,
        link_map,
        media_map,
        keep_structural: false,
    };
    let mut footnotes = HashMap::new();

    let Some(aside) = top.iter().find(|n| {
        tag_name(n).as_deref() == Some("section")
            || tag_name(n).as_deref() == Some("aside")
                && attr_value(n, "id").as_deref() == Some("footnotes")
    }) else {
        return footnotes;
    };
    let Some(ol) = element_children(aside)
        .into_iter()
        .find(|n| tag_name(n).as_deref() == Some("ol"))
    else {
        return footnotes;
    };

    for li in element_children(&ol) {
        if tag_name(&li).as_deref() != Some("li") {
            continue;
        }
        let Some(id) = attr_value(&li, "id") else {
            continue;
        };
        // Prefer the first <p> inside the <li>, falling back to the whole <li>.
        let text = if let Some(p) = element_children(&li)
            .into_iter()
            .find(|n| tag_name(n).as_deref() == Some("p"))
        {
            serialize_children(&p, &ctx)
        } else {
            serialize_children(&li, &ctx)
        };
        footnotes.insert(id, text);
    }
    footnotes
}

/// Converts a single top-level node handle into content blocks. Returns an empty vector when
/// the node should be skipped (footnote containers, dropped elements, insignificant whitespace).
///
/// A single node can yield several blocks: an image embedded inside a `<p>`/`<div>` is split out
/// into its own `Image` block (with the surrounding inline text kept as separate `Paragraph`
/// blocks), because EditorJS cannot render an image inline within a paragraph.
fn node_to_blocks(
    section: &Section,
    node: &Handle,
    footnotes: &HashMap<String, String>,
    endnotes: bool,
    shift_headings: bool,
    link_map: &HashMap<String, String>,
    media_map: &HashMap<String, (String, String)>,
) -> Vec<NewContentBlock> {
    if let NodeData::Text { contents } = &node.data {
        let text = contents.borrow().to_string();
        if text.trim().is_empty() {
            return vec![];
        }
        return vec![NewContentBlock::new(
            section,
            BlockType::Paragraph,
            BlockData::Paragraph {
                text: escape_html(&text, false),
            },
            vec![],
        )];
    }

    let Some(tag) = tag_name(node) else {
        return vec![];
    };
    let classes = class_list(node);

    // Skip footnote containers (extracted separately) and non-content elements.
    if classes.iter().any(|c| c == "footnotes_reference_container") {
        return vec![];
    }
    if tag == "aside" && attr_value(node, "id").as_deref() == Some("footnotes") {
        return vec![];
    }
    if is_dropped_element(&tag) {
        return vec![];
    }

    let ctx = Ctx {
        footnotes: Some(footnotes),
        endnotes,
        link_map,
        media_map,
        keep_structural: false,
    };
    let raw_ctx = Ctx {
        keep_structural: true,
        ..ctx
    };

    match tag.as_str() {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let mut level = tag.as_bytes()[1] - b'0';
            if shift_headings && level > 1 {
                level -= 1;
            }
            let text = serialize_children(node, &ctx);
            vec![NewContentBlock::new(
                section,
                BlockType::Heading,
                BlockData::Heading { text, level },
                classes,
            )]
        }
        "p" | "div" => container_to_blocks(
            section,
            node,
            footnotes,
            endnotes,
            shift_headings,
            link_map,
            media_map,
            classes,
        ),
        "ul" | "ol" => {
            let style = if tag == "ol" { "ordered" } else { "unordered" }.to_string();
            let mut items: Vec<String> = vec![];
            for li in element_children(node) {
                if tag_name(&li).as_deref() == Some("li") {
                    items.push(serialize_children(&li, &ctx));
                }
            }
            if items.is_empty() {
                vec![NewContentBlock::new(
                    section,
                    BlockType::Raw,
                    BlockData::Raw {
                        html: serialize_node(node, &raw_ctx),
                    },
                    classes,
                )]
            } else {
                vec![NewContentBlock::new(
                    section,
                    BlockType::List,
                    BlockData::List { style, items },
                    classes,
                )]
            }
        }
        "blockquote" => {
            let text = serialize_children(node, &ctx);
            vec![NewContentBlock::new(
                section,
                BlockType::Quote,
                BlockData::Quote {
                    text,
                    caption: String::new(),
                    alignment: "left".to_string(),
                },
                classes,
            )]
        }
        "figure" | "img" => image_or_raw_block(section, node, &tag, &ctx, media_map, classes)
            .into_iter()
            .collect(),
        "video" | "audio" => media_raw_block(section, node, &tag, media_map, classes)
            .into_iter()
            .collect(),
        _ => vec![NewContentBlock::new(
            section,
            BlockType::Raw,
            BlockData::Raw {
                html: serialize_node(node, &raw_ctx),
            },
            classes,
        )],
    }
}

/// Converts a `<p>`/`<div>` (or any block container) into blocks. Inline content is gathered
/// into `Paragraph` blocks; embedded images become standalone `Image` blocks; and nested
/// block-level elements (`<p>`, `<div>`, headings, lists, figures, tables, …) are converted
/// recursively so their structure — and any images they contain — is not flattened into inline
/// `<img>` markup (which EditorJS cannot render). When the element holds only inline content,
/// this yields a single `Paragraph` block identical to the previous behavior.
#[allow(clippy::too_many_arguments)]
fn container_to_blocks(
    section: &Section,
    node: &Handle,
    footnotes: &HashMap<String, String>,
    endnotes: bool,
    shift_headings: bool,
    link_map: &HashMap<String, String>,
    media_map: &HashMap<String, (String, String)>,
    classes: Vec<String>,
) -> Vec<NewContentBlock> {
    let ctx = Ctx {
        footnotes: Some(footnotes),
        endnotes,
        link_map,
        media_map,
        keep_structural: false,
    };

    // A child forces the container to be split when it is a block-level image or a nested
    // block-level element; otherwise the whole container is a single inline paragraph.
    let is_block_child = |kid: &Handle| -> bool {
        child_block_image(kid).is_some()
            || tag_name(kid)
                .map(|t| !is_inline_element(&t) && !is_dropped_element(&t))
                .unwrap_or(false)
    };

    let kids = children(node);
    if !kids.iter().any(is_block_child) {
        let text = serialize_children(node, &ctx);
        return vec![NewContentBlock::new(
            section,
            BlockType::Paragraph,
            BlockData::Paragraph { text },
            classes,
        )];
    }

    let mut blocks: Vec<NewContentBlock> = vec![];
    let mut pending = String::new();
    for (i, kid) in kids.iter().enumerate() {
        // A block-level image (possibly wrapped in a link) becomes its own Image block.
        if let Some(img) = child_block_image(kid) {
            flush_paragraph(section, &mut pending, &classes, &mut blocks);
            let img_tag = tag_name(&img).unwrap_or_default();
            if let Some(block) =
                image_or_raw_block(section, &img, &img_tag, &ctx, media_map, classes.clone())
            {
                blocks.push(block);
            }
            continue;
        }
        // A nested block-level element is converted recursively so its own children (paragraphs,
        // headings, images, …) are emitted as proper blocks instead of inline markup.
        if let Some(tag) = tag_name(kid) {
            if !is_inline_element(&tag) && !is_dropped_element(&tag) {
                flush_paragraph(section, &mut pending, &classes, &mut blocks);
                blocks.extend(node_to_blocks(
                    section,
                    kid,
                    footnotes,
                    endnotes,
                    shift_headings,
                    link_map,
                    media_map,
                ));
                continue;
            }
        }
        match &kid.data {
            NodeData::Text { contents } => {
                let text = contents.borrow().to_string();
                if text.trim().is_empty() {
                    if neighbor_is_inline(&kids, i, false) && neighbor_is_inline(&kids, i, true) {
                        pending.push(' ');
                    }
                } else {
                    pending.push_str(&escape_html(&text, false));
                }
            }
            NodeData::Element { .. } => pending.push_str(&serialize_node(kid, &ctx)),
            _ => {}
        }
    }
    flush_paragraph(section, &mut pending, &classes, &mut blocks);
    blocks
}

/// If `child` is (or wraps only) an image that should become its own block, returns the
/// `<img>`/`<figure>`/`<picture>` handle to build an `Image` block from. Inline wrappers
/// (a linked or emphasized image) qualify only when their sole significant content is the image,
/// so a `<p>` with a small inline icon inside a sentence keeps the icon inline.
fn child_block_image(child: &Handle) -> Option<Handle> {
    let tag = tag_name(child)?;
    match tag.as_str() {
        "img" | "figure" | "picture" => Some(child.clone()),
        "a" | "span" | "strong" | "em" | "b" | "i" => {
            let img = find_descendant(child, &|tag| tag == "img")?;
            let mut text = String::new();
            collect_text(child, &mut text);
            if text.trim().is_empty() {
                Some(img)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Emits the accumulated inline content as a `Paragraph` block (if non-empty) and clears it.
fn flush_paragraph(
    section: &Section,
    pending: &mut String,
    classes: &[String],
    blocks: &mut Vec<NewContentBlock>,
) {
    if !pending.trim().is_empty() {
        blocks.push(NewContentBlock::new(
            section,
            BlockType::Paragraph,
            BlockData::Paragraph {
                text: pending.trim().to_string(),
            },
            classes.to_vec(),
        ));
    }
    pending.clear();
}

/// Builds an `Image` block from an `<img>`/`<figure>`, using the downloaded copy when present.
/// Falls back to a `Raw` block when no usable image source is found.
fn image_or_raw_block(
    section: &Section,
    node: &Handle,
    tag: &str,
    ctx: &Ctx,
    media_map: &HashMap<String, (String, String)>,
    classes: Vec<String>,
) -> Option<NewContentBlock> {
    let (src, caption) = if tag == "img" {
        (attr_value(node, "src").unwrap_or_default(), None)
    } else {
        let src = find_descendant(node, &|tag| tag == "img")
            .and_then(|img| attr_value(&img, "src"))
            .unwrap_or_default();
        let caption = find_descendant(node, &|tag| tag == "figcaption")
            .map(|fc| serialize_children(&fc, ctx));
        (src, caption)
    };

    if src.is_empty() {
        let raw_ctx = Ctx {
            keep_structural: true,
            ..*ctx
        };
        return Some(NewContentBlock::new(
            section,
            BlockType::Raw,
            BlockData::Raw {
                html: serialize_node(node, &raw_ctx),
            },
            classes,
        ));
    }

    let (url, filename) = media_map
        .get(&src)
        .cloned()
        .unwrap_or_else(|| (src.clone(), derive_filename(&src)));

    Some(NewContentBlock::new(
        section,
        BlockType::Image,
        BlockData::Image {
            file: crate::projects::api::UploadedImage { url, filename },
            caption,
            with_border: false,
            with_background: false,
            stretched: false,
        },
        classes,
    ))
}

/// Builds a `Raw` block for a `<video>`/`<audio>` element, using the downloaded copy when
/// present and rewriting the source to the project-internal URL.
fn media_raw_block(
    section: &Section,
    node: &Handle,
    tag: &str,
    media_map: &HashMap<String, (String, String)>,
    classes: Vec<String>,
) -> Option<NewContentBlock> {
    let src = attr_value(node, "src")
        .filter(|s| is_http_url(s))
        .or_else(|| {
            find_descendant(node, &|tag| tag == "source").and_then(|s| attr_value(&s, "src"))
        })
        .filter(|s| !s.is_empty())?;

    let url = media_map
        .get(&src)
        .map(|(u, _)| u.clone())
        .unwrap_or_else(|| src.clone());

    Some(NewContentBlock::new(
        section,
        BlockType::Raw,
        BlockData::Raw {
            html: format!(
                "<{tag} controls src=\"{}\"></{tag}>",
                escape_html(&url, true)
            ),
        },
        classes,
    ))
}

/// Contains preprocessing methods that get called, BEFORE pandoc is executed.
mod preprocess {
    use regex::Regex;
    use std::sync::LazyLock;

    static CITATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\\(cite|footcite|footcitetext|fullcite|footfullcite)(?:\[[^\]]*?\])?(?:\[[^\]]*?\])?\{(.*?)\}").unwrap()
    });

    /// Preprocessing for latex input
    /// Replaces all endnotes with footnotes since endnotes are not supported by pandoc
    /// Finds all citations and replaces them with a temporary mark which survives pandoc
    pub fn latex(mut input: String) -> (String, Vec<String>) {
        let mut marks = Vec::new();

        input = CITATION
            .replace_all(&input, |caps: &regex::Captures| {
                let key = &caps[2];
                marks.push(key.to_string());
                format!("vb-cite-{}", marks.len() - 1)
            })
            .to_string();

        (input.replace("\\endnote", "\\footnote"), marks)
    }
}

mod postprocess {
    use regex::Regex;
    use std::sync::LazyLock;

    static CITATION_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"vb-cite-(\d+)").unwrap());

    pub fn latex(mut input: String, marks: Vec<String>) -> String {
        // Replace temporary citation marks with actual citations
        input = CITATION_MARK
            .replace_all(&input, |caps: &regex::Captures| {
                let num = match caps[1].parse::<usize>() {
                    Ok(num) => num,
                    Err(e) => {
                        warn!("Warning: couldn't parse vb-cite- citation number: {}", e);
                        return String::from("invalid-citation!");
                    }
                };
                format!(
                    "<citation data-key=\"{}\">C</citation>",
                    marks.get(num).unwrap_or(&"".to_string())
                )
            })
            .to_string();

        input
    }
}

/// Runs the CPU-heavy language detection on the blocking thread pool, so it doesn't stall the
/// async runtime. Returns `input` together with the detected language (`None` if the feature is
/// disabled or detection fails).
async fn detect_language_off_runtime<T, F>(input: T, detect: F) -> (T, Option<language::Language>)
where
    T: Send + Sync + 'static,
    F: FnOnce(&T) -> Option<language::Language> + Send + 'static,
{
    if !cfg!(feature = "language_detection") {
        return (input, None);
    }
    let input = std::sync::Arc::new(input);
    let task_input = input.clone();
    let lang = match spawn_blocking(move || detect(&task_input)).await {
        Ok(lang) => lang,
        Err(e) => {
            warn!("Language detection failed: {}", e);
            None
        }
    };
    let input = std::sync::Arc::into_inner(input).expect("detection task has finished");
    (input, lang)
}

/// Stand-ins for the language detection so the `cfg!(feature = "language_detection")` call sites
/// still type-check when the feature (and with it the `lingua` dependency) is disabled.
#[cfg(not(feature = "language_detection"))]
mod no_language_detection {
    use super::NewContentBlock;

    pub fn detect_language_for_text(_text: &str) -> Option<language::Language> {
        None
    }

    pub fn detect_language_for_blocks(_blocks: &[NewContentBlock]) -> Option<language::Language> {
        None
    }
}

/// Authors of a WordPress post, as resolved by [`ImportProcessor::resolve_wp_authors`].
#[derive(Debug, Default)]
struct ResolvedAuthors {
    authors: Vec<PersonUuidOrString>,
    /// Persons that only exist in memory (see [`ImportedSection::persons`])
    persons: Vec<Person>,
}

/// Name particles that belong to the last name when they directly precede it.
const NAME_PARTICLES: &[&str] = &[
    "van", "von", "de", "der", "den", "di", "da", "du", "del", "della", "la", "le", "zu", "zur",
    "ter", "ten", "dos", "das", "bin", "ibn", "al", "el", "af", "av", "op", "het", "'t",
];

/// Generational suffixes that stay attached to the last name.
const NAME_SUFFIXES: &[&str] = &["jr", "sr", "ii", "iii", "iv"];

/// Splits a display name into (first names, last names). The last word is the last name, extended
/// to the left by name particles ("van", "von", "de", ...) and extended by a trailing generational
/// suffix ("Jr."). Multi-word last names without particles can't be told apart from middle names.
fn split_name(name: &str) -> (Option<String>, String) {
    let tokens: Vec<&str> = name.split_whitespace().collect();
    if tokens.len() < 2 {
        return (None, tokens.join(" "));
    }
    let mut start = tokens.len() - 1;
    let last = tokens[start].trim_end_matches('.').to_lowercase();
    if tokens.len() >= 3 && NAME_SUFFIXES.contains(&last.as_str()) {
        start -= 1;
    }
    while start > 1 && NAME_PARTICLES.contains(&tokens[start - 1].to_lowercase().as_str()) {
        start -= 1;
    }
    (Some(tokens[..start].join(" ")), tokens[start..].join(" "))
}

/// Converts an html snippet (e.g. a WordPress user description) to plain text. Paragraph and
/// line breaks become newlines; `<script>` and `<style>` content is dropped.
fn html_to_plain_text(html: &str) -> String {
    fn walk(handle: &Handle, out: &mut String) {
        match &handle.data {
            NodeData::Text { contents } => out.push_str(&contents.borrow()),
            NodeData::Element { .. } => {
                let tag = tag_name(handle).unwrap_or_default();
                if matches!(tag.as_str(), "script" | "style") {
                    return;
                }
                if tag == "br" {
                    out.push('\n');
                }
                for child in handle.children.borrow().iter() {
                    walk(child, out);
                }
                if matches!(tag.as_str(), "p" | "div" | "li") {
                    out.push('\n');
                }
            }
            _ => {}
        }
    }

    let dom = parse_dom(html);
    let mut out = String::with_capacity(html.len());
    for node in top_level_nodes(&dom) {
        walk(&node, &mut out);
    }
    out.lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Where imported sections are added: as children of `parent_id`, as instances of `view`
#[derive(Debug, Clone, PartialEq)]
pub struct ImportTarget {
    pub parent_id: uuid::Uuid,
    pub view: String,
}

/// The first of the `addable_views` of `parent_view` that has a field with the `Content` role
fn content_view<'a>(layout: &'a TemplateLayout, parent_view: &str) -> Option<&'a str> {
    layout
        .view(parent_view)?
        .addable_views
        .iter()
        .find_map(|name| {
            values::role_field(layout, name, FieldRole::Content).map(|_| name.as_str())
        })
}

/// Where to import into: below `parent` (its id and view) if given, else below the first root
/// section that may contain a view with a `Content` role.
pub fn import_target(
    layout: &TemplateLayout,
    tree: &ProjectViews,
    parent: Option<(uuid::Uuid, &str)>,
) -> Result<ImportTarget, ImportError> {
    if let Some((parent_id, parent_view)) = parent {
        let view = content_view(layout, parent_view).ok_or(ImportError::NoImportTarget)?;
        return Ok(ImportTarget {
            parent_id,
            view: view.to_string(),
        });
    }
    layout
        .root_views
        .iter()
        .find_map(|root| {
            let view = content_view(layout, root)?;
            Some(ImportTarget {
                parent_id: tree.0.get(root)?.id,
                view: view.to_string(),
            })
        })
        .ok_or(ImportError::NoImportTarget)
}

/// An [`ImportDestination`] resolved against the layout of its project, see
/// [`ImportProcessor::resolve_destination`]
pub struct ResolvedDestination {
    pub project_id: uuid::Uuid,
    pub layout: TemplateLayout,
    pub target: ImportTarget,
}

/// A value for the field with a role, with the name of the imported data it comes from
pub type RoleValue = (FieldRole, FieldValue, &'static str);

/// The values of `metadata` for the fields with the matching roles, each with the name of the
/// imported data (for the log of what a layout has no field for), and the custom fields without
/// a role (the WordPress fields are taken out, see [`WpFields::take`]).
pub fn role_values(
    metadata: &SectionMetadata,
) -> (Vec<RoleValue>, HashMap<String, serde_json::Value>) {
    let text =
        |value: &str| (!value.trim().is_empty()).then(|| FieldValue::Text(value.to_string()));
    let mut custom_fields = metadata.custom_fields.clone();
    let wp = WpFields::take(&mut custom_fields);
    let doi = metadata
        .identifiers
        .iter()
        .find(|identifier| identifier.identifier_type == IdentifierType::DOI)
        .map(|identifier| identifier.value.as_str())
        .or(wp.doi.as_deref());
    let values = [
        (FieldRole::Title, text(&metadata.title), "title"),
        (
            FieldRole::Subtitle,
            metadata
                .subtitle
                .as_deref()
                .or(wp.subheadline.as_deref())
                .and_then(text),
            "subtitle",
        ),
        (
            FieldRole::Authors,
            (!metadata.authors.is_empty()).then(|| FieldValue::Persons(metadata.authors.clone())),
            "authors",
        ),
        (
            FieldRole::WebUrl,
            metadata.web_url.as_deref().and_then(text),
            "link",
        ),
        (FieldRole::Doi, doi.and_then(text), "doi"),
        (
            FieldRole::Published,
            metadata.published.map(FieldValue::Date),
            "date",
        ),
        (
            FieldRole::LastModified,
            metadata.last_changed.map(FieldValue::DateTime),
            "modified",
        ),
        (
            FieldRole::Language,
            metadata
                .lang
                .map(|language| FieldValue::Languages(vec![language])),
            "language",
        ),
        (
            FieldRole::WpSlug,
            wp.slug.as_deref().and_then(text),
            "wp_slug",
        ),
        (
            FieldRole::WpTags,
            (!wp.tags.is_empty()).then(|| {
                FieldValue::GndTags(
                    wp.tags
                        .iter()
                        .map(|title| Keyword {
                            title: title.clone(),
                            gnd: None,
                        })
                        .collect(),
                )
            }),
            "wp_tags",
        ),
        (
            FieldRole::Copyright,
            wp.copyright.as_deref().and_then(text),
            "copyright",
        ),
    ]
    .into_iter()
    .filter_map(|(role, value, what)| Some((role, value?, what)))
    .collect();
    (values, custom_fields)
}

/// One `key`/`value` row (see [`FieldRole::CustomFields`]) per custom field, ordered by key.
/// Strings are stored as they are (empty ones too, as an empty value is different from none),
/// other values as JSON.
pub fn custom_field_rows(custom_fields: HashMap<String, serde_json::Value>) -> Vec<FieldValues> {
    let mut custom_fields: Vec<_> = custom_fields.into_iter().collect();
    custom_fields.sort_by(|a, b| a.0.cmp(&b.0));
    custom_fields
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                serde_json::Value::String(text) => text,
                value => value.to_string(),
            };
            FieldValues(HashMap::from([
                (CUSTOM_FIELD_KEY.to_string(), FieldValue::Text(key)),
                (CUSTOM_FIELD_VALUE.to_string(), FieldValue::Text(value)),
            ]))
        })
        .collect()
}

/// An imported section in the layout of its project
#[derive(Debug)]
pub struct ConvertedSection {
    pub section: crate::templates_editor::template::Section,
    /// Binary yrs states of the section's documents (its content), by document id
    pub docs: HashMap<uuid::Uuid, Vec<u8>>,
    /// Imported data the layout has no field for, for the import log
    pub dropped: Vec<String>,
}

/// Creates a section of `view` from an imported section, setting every value through its role
/// (see [`role_values`]). Custom fields go to the field with the `CustomFields` role. Sub
/// sections of the import become children if `view` may contain itself, else they are dropped.
pub fn import_into(layout: &TemplateLayout, view: &str, imported: &Section) -> ConvertedSection {
    let mut section = values::instantiate(layout, view).expect("the target view exists");
    let mut docs = HashMap::new();
    let mut dropped = vec![];
    let metadata = &imported.metadata;

    let mut set = |role: FieldRole, value: FieldValue| {
        values::role_field(layout, view, role)
            .and_then(|field| field.set(&mut section, value))
            .is_some()
    };
    let (role_values, custom_fields) = role_values(metadata);
    for (role, value, what) in role_values {
        if !set(role, value) {
            dropped.push(what.to_string());
        }
    }
    if !metadata.editors.is_empty() {
        dropped.push("editors".to_string());
    }
    if !custom_fields.is_empty() {
        let mut keys: Vec<String> = custom_fields.keys().cloned().collect();
        if !set(
            FieldRole::CustomFields,
            FieldValue::List(custom_field_rows(custom_fields)),
        ) {
            keys.sort();
            dropped.extend(keys);
        }
    }

    match values::role_field(layout, view, FieldRole::Content).and_then(|field| field.get(&section))
    {
        Some(FieldValue::Yrs(doc)) => {
            docs.insert(*doc, imported.content.clone());
        }
        _ if !imported.content.is_empty() => dropped.push("content".to_string()),
        _ => {}
    }

    let nests = layout.accepts_child(view, view);
    for sub_section in &imported.sub_sections {
        if nests {
            let child = import_into(layout, view, sub_section);
            docs.extend(child.docs);
            dropped.extend(child.dropped);
            section.children.push(child.section);
        } else {
            dropped.push(format!("sub section `{}`", sub_section.metadata.title));
        }
    }
    dropped.dedup();

    ConvertedSection {
        section,
        docs,
        dropped,
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::templates_editor::legacy_template::*;
    use serde_json::json;
    use uuid::Uuid;

    fn wordpress_post() -> Section {
        Section {
            id: Some(Uuid::new_v4()),
            css_classes: vec![],
            sub_sections: vec![],
            content: vec![1, 2, 3],
            visible_in_toc: true,
            metadata: SectionMetadata {
                title: "Post".to_string(),
                toc_title_subtitle_override: None,
                subtitle: Some("Sub".to_string()),
                authors: vec![PersonUuidOrString::NameString("Ada".to_string())],
                editors: vec![],
                web_url: Some("https://example.org/post".to_string()),
                identifiers: vec![Identifier {
                    id: None,
                    name: "DOI".to_string(),
                    value: "10.1/x".to_string(),
                    identifier_type: IdentifierType::DOI,
                }],
                published: chrono::NaiveDate::from_ymd_opt(2026, 1, 2),
                last_changed: chrono::NaiveDate::from_ymd_opt(2026, 1, 3)
                    .unwrap()
                    .and_hms_opt(4, 5, 6),
                lang: language::Language::from_tag("de-DE"),
                custom_fields: serde_json::from_value(json!({
                    "wp_slug": "post",
                    "wp_tags": [3, 7],
                    "wp_tags_resolved": ["Law", "Courts"],
                    "wp_categories": [1],
                    "wp_acf": {"doi": "10.1/x", "copyright": "CC", "subheadline": "Sub", "image": false, "teaser": "t"}
                }))
                .unwrap(),
            },
        }
    }

    #[test]
    fn imports_wordpress_metadata_through_roles() {
        let layout = legacy_layout();
        let imported = import_into(&layout, SECTION_VIEW, &wordpress_post());
        let values = &imported.section.values.0;
        let text = |s: &str| FieldValue::Text(s.to_string());
        assert_eq!(values[TITLE], text("Post"));
        assert_eq!(values[SUBTITLE], text("Sub"));
        assert_eq!(values[WEB_URL], text("https://example.org/post"));
        assert_eq!(values[DOI], text("10.1/x"));
        assert_eq!(values[COPYRIGHT], text("CC"));
        assert_eq!(values[WP_SLUG], text("post"));
        assert!(matches!(&values[WP_TAGS], FieldValue::GndTags(tags) if tags[0].title == "Law"));
        assert!(matches!(values[PUBLISHED], FieldValue::Date(_)));
        assert!(matches!(values[LAST_CHANGED], FieldValue::DateTime(_)));
        assert!(matches!(&values[LANGUAGE], FieldValue::Languages(l) if l.len() == 1));
        let FieldValue::Yrs(doc) = values[CONTENT] else {
            panic!("content document expected")
        };
        assert_eq!(imported.docs[&doc], vec![1, 2, 3]);
        assert!(imported.dropped.is_empty(), "{:?}", imported.dropped);
        // what has no role is kept as custom field
        assert_eq!(
            values[CUSTOM_FIELDS],
            FieldValue::List(custom_field_rows(HashMap::from([
                ("wp_acf".to_string(), json!({"image": false, "teaser": "t"})),
                ("wp_categories".to_string(), json!([1])),
            ])))
        );
    }

    #[test]
    fn values_without_role_are_dropped() {
        let layout: TemplateLayout = serde_json::from_value(json!({
            "root_views": ["blog"],
            "views": [
                {"name": "blog", "addable_views": ["post"]},
                {"name": "post", "fields": [
                    {"name": "headline", "type": "text", "role": "title"},
                    {"name": "when", "type": "date_time", "role": "published"},
                    {"name": "tags", "type": "select", "options": [], "allow_other": true, "multiple": true, "role": "wp_tags"},
                    {"name": "body", "type": "block_editor", "role": "content"}
                ]}
            ]
        }))
        .unwrap();
        let tree = ProjectViews(HashMap::from([(
            "blog".to_string(),
            values::instantiate(&layout, "blog").unwrap(),
        )]));
        let target = import_target(&layout, &tree, None).unwrap();
        assert_eq!(target.view, "post");
        assert_eq!(target.parent_id, tree.0["blog"].id);

        let imported = import_into(&layout, "post", &wordpress_post());
        let values = &imported.section.values.0;
        assert_eq!(values["headline"], FieldValue::Text("Post".to_string()));
        assert!(matches!(values["when"], FieldValue::DateTime(_)));
        assert!(matches!(&values["tags"], FieldValue::Choices(tags) if tags.len() == 2));
        for dropped in [
            "subtitle",
            "authors",
            "link",
            "doi",
            "modified",
            "language",
            "wp_slug",
            "copyright",
            "wp_acf",
            "wp_categories",
        ] {
            assert!(imported.dropped.contains(&dropped.to_string()), "{dropped}");
        }
    }

    #[test]
    fn layouts_without_content_role_have_no_target() {
        let layout: TemplateLayout = serde_json::from_value(json!({
            "root_views": ["meta"],
            "views": [{"name": "meta", "fields": [{"name": "title", "type": "text"}]}]
        }))
        .unwrap();
        assert!(matches!(
            import_target(&layout, &ProjectViews::default(), None),
            Err(ImportError::NoImportTarget)
        ));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sanitize_html_removes_script_and_keeps_formatting() {
        let html = sanitize_html(
            r#"<p>An <b>abstract</b> <img src=x onerror="alert(1)"><script>alert(2)</script></p><div>line<br>two</div><a href=" javascript:alert(3)">link</a>"#,
        );
        assert_eq!(
            html,
            r#"<p>An <b>abstract</b> <img src="x"></p><div>line<br>two</div><a>link</a>"#
        );
        assert_eq!(sanitize_html(&html), html);
        assert_eq!(sanitize_html("a &lt; b &amp; c"), "a &lt; b &amp; c");
        assert_eq!(
            sanitize_html(r#"<a href="https://example.org">x</a>"#),
            r#"<a href="https://example.org">x</a>"#
        );
    }

    use super::*;
    use crate::db::repositories::users;
    use crate::settings::{ExportServer, Settings};
    use crate::storage::project_storage::current::Bibliography;
    use crate::storage::project_storage::sections::content::current::decode_yjs_content;
    use sqlx::PgPool;
    use uuid::Uuid;

    fn dummy_settings() -> Settings {
        Settings {
            app_title: "test".to_string(),
            project_cache_time: 0,
            data_path: "/tmp".to_string(),
            database_max_connections: 1,
            file_lock_timeout: 0,
            backup_to_file_interval: 0,
            max_connections_to_rendering_server: 0,
            max_import_threads: 0,
            export_servers: vec![ExportServer {
                hostname: "".to_string(),
                port: 0,
                domain_name: "".to_string(),
            }],
            ..crate::session::login::integration_tests::test_settings()
        }
    }

    fn make_processor(pool: PgPool) -> ImportProcessor {
        ImportProcessor {
            settings: dummy_settings(),
            pool,
            collab: Arc::default(),
            job_queue: RwLock::new(VecDeque::new()),
            job_archive: RwLock::new(HashMap::new()),
        }
    }

    async fn seed_project(pool: &PgPool) -> Uuid {
        let team_id = users::ensure_default_team(pool).await.unwrap();
        sqlx::query_scalar!(
            "INSERT INTO projects (title, owner_team_id) VALUES ('Test', $1) RETURNING id",
            team_id
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Fetches the (single) section imported into `project_id` (a child of the `contents` root
    /// section of the legacy layout) and returns the decoded content of its document.
    async fn imported_blocks(
        pool: &PgPool,
        settings: &Settings,
        project_id: Uuid,
    ) -> Vec<NewContentBlock> {
        use crate::templates_editor::legacy_template::{CONTENT, CONTENTS_VIEW};
        use crate::templates_editor::template::FieldValue;
        let tree = crate::db::repositories::project_sections::get_tree(pool, project_id)
            .await
            .unwrap();
        let children = &tree.0[CONTENTS_VIEW].children;
        assert_eq!(children.len(), 1);
        let FieldValue::Yrs(doc) = children[0].values.0[CONTENT] else {
            panic!("content document expected")
        };
        let state = crate::db::section_content::read(settings, doc)
            .await
            .unwrap();
        decode_yjs_content(&state).unwrap()
    }

    fn empty_section() -> Section {
        Section {
            id: Some(Uuid::new_v4()),
            css_classes: vec![],
            sub_sections: vec![],
            content: vec![],
            visible_in_toc: true,
            metadata: SectionMetadata {
                title: "Imported".to_string(),
                toc_title_subtitle_override: None,
                subtitle: None,
                authors: vec![],
                editors: vec![],
                web_url: None,
                identifiers: vec![],
                published: None,
                last_changed: None,
                lang: None,
                custom_fields: HashMap::new(),
            },
        }
    }

    #[sqlx::test]
    async fn wp_footnote_plugin_is_converted_into_note_span(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());
        let section = empty_section();

        // Minimal WP-footnote-plugin-ish structure that matches the extractor.
        // Note reference: <a><sup class="footnote_plugin_tooltip_text" id="footnote_tooltip_1">1</sup></a>
        // Footnote table: backlink id="footnote_reference_1" => text in td. (tooltip -> reference replacement)
        let html = r##"
<p>Text <a href="#"><sup class="footnote_plugin_tooltip_text" id="footnote_tooltip_1">1</sup></a></p>
<div class="footnotes_reference_container">
  <span>ignored</span>
  <div>
    <table>
      <thead></thead>
      <tbody>
        <tr>
          <th><a class="footnote_backlink" id="footnote_reference_1">↩</a></th>
          <td class="footnote_plugin_text">Footnote <em>content</em></td>
        </tr>
      </tbody>
    </table>
  </div>
</div>
"##
        .to_string();

        processor
            .import_html_from_wp(section, html, project_id, false, false, false)
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;
        // The trailing footnotes container must be skipped; only the paragraph remains.
        assert_eq!(blocks.len(), 1);

        let para = &blocks[0];
        let BlockData::Paragraph { text } = &para.data else {
            panic!("expected first block to be paragraph");
        };
        assert!(text.contains("<span class=\"note\""));
        assert!(text.contains("note-type=\"footnote\""));
        assert!(text.contains("Footnote"));
        // Ensure the plugin table cell wrapper is stripped and only inner HTML is preserved.
        assert!(!text.contains("<td"));

        // Verify that the ID is a valid UUID v4
        uuid::Uuid::parse_str(&para.id).expect("Block ID should be a valid UUID");
        Ok(())
    }

    #[sqlx::test]
    async fn pandoc_footnote_is_converted_into_note_span_and_footnotes_are_skipped(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());

        let html = r#"
<p>Hello<a role="doc-noteref"><sup>1</sup></a></p>
<aside id="footnotes"><ol><li id="fn1"><p>FN one <a role="doc-backlink">↩</a></p></li></ol></aside>
"#
        .to_string();

        processor
            .import_html_from_pandoc(
                html,
                &processor
                    .resolve_destination(project_id.into())
                    .await
                    .unwrap(),
                false,
                false,
                false,
            )
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;
        assert_eq!(blocks.len(), 1);

        let BlockData::Paragraph { text } = &blocks[0].data else {
            panic!("expected paragraph");
        };
        assert!(text.contains("<span class=\"note\""));
        assert!(text.contains("note-type=\"footnote\""));
        assert!(text.contains("FN one"));
        assert!(!text.contains("doc-backlink"));

        // Verify UUID
        uuid::Uuid::parse_str(&blocks[0].id).expect("Block ID should be a valid UUID");
        Ok(())
    }

    #[sqlx::test]
    async fn whitespace_between_inline_elements_is_preserved(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());
        let section = empty_section();

        // The space separating the two links is significant: dropping it would join the
        // words into "onetwo" on re-serialization.
        let html =
            r#"<p>see <a href="https://a">one</a> <a href="https://b">two</a></p>"#.to_string();

        processor
            .import_html_from_wp(section, html, project_id, false, false, false)
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;
        assert_eq!(blocks.len(), 1);
        let BlockData::Paragraph { text } = &blocks[0].data else {
            panic!("expected paragraph");
        };
        assert!(
            text.contains("</a> <a"),
            "space between inline elements must be preserved, got: {text}"
        );
        assert!(!text.contains("onetwo"));
        Ok(())
    }

    /// Helper that imports a WordPress HTML fragment and returns the decoded blocks.
    async fn import_wp_blocks(pool: &PgPool, html: &str) -> Vec<NewContentBlock> {
        let project_id = seed_project(pool).await;
        let processor = make_processor(pool.clone());
        processor
            .import_html_from_wp(
                empty_section(),
                html.to_string(),
                project_id,
                false,
                false,
                false,
            )
            .await
            .unwrap();
        imported_blocks(pool, &processor.settings, project_id).await
    }

    fn first_paragraph_text(blocks: &[NewContentBlock]) -> String {
        match &blocks[0].data {
            BlockData::Paragraph { text } => text.clone(),
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    fn job(project_id: Uuid, import_data: ImportJobData) -> ImportJob {
        ImportJob {
            id: Uuid::new_v4(),
            project_id,
            parent_section_id: None,
            convert_footnotes_to_endnotes: false,
            shift_headings_up: false,
            convert_links: false,
            import_author_names: false,
            import_data,
        }
    }

    fn status_of(processor: &ImportProcessor, job_id: &Uuid) -> ImportStatus {
        processor
            .job_archive
            .read()
            .unwrap()
            .get(job_id)
            .cloned()
            .expect("job has a status")
    }

    #[sqlx::test]
    async fn failed_wordpress_links_import_stays_failed(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool);
        let job = job(
            project_id,
            ImportJobData::WordpressLinks(vec!["not a url".to_string()]),
        );
        let job_id = job.id;
        processor.process_wordpress_links(job).await;
        assert!(matches!(
            status_of(&processor, &job_id),
            ImportStatus::Failed(ImportError::WordPressApiError(
                WordpressAPIError::InvalidURL
            ))
        ));
        Ok(())
    }

    #[sqlx::test]
    async fn failed_file_import_stays_failed(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool);
        let job = job(
            project_id,
            ImportJobData::FileImport(FileImportData {
                files_to_process: VecDeque::from([(
                    "/tmp/vb-test-does-not-exist".to_string(),
                    ContentType::Plain,
                )]),
                bib_file: None,
            }),
        );
        let job_id = job.id;
        processor.process_file_import(job).await;
        assert!(matches!(
            status_of(&processor, &job_id),
            ImportStatus::Failed(ImportError::InvalidFile)
        ));
        Ok(())
    }

    #[sqlx::test]
    async fn successful_import_is_complete(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool);
        let job = job(project_id, ImportJobData::WordpressLinks(vec![]));
        let job_id = job.id;
        processor.process_wordpress_links(job).await;
        assert!(matches!(
            status_of(&processor, &job_id),
            ImportStatus::Complete
        ));
        Ok(())
    }

    #[test]
    fn host_normalization_rejects_anything_that_could_alter_the_request_url() {
        assert_eq!(normalize_host("example.org"), Some("example.org".into()));
        assert_eq!(
            normalize_host(" https://example.org:8443/ "),
            Some("example.org:8443".into())
        );
        for bad in [
            "",
            "example.org/path",
            "user@example.org",
            "a b.org",
            "https://",
        ] {
            assert_eq!(normalize_host(bad), None, "{bad}");
        }
    }

    #[sqlx::test]
    async fn fetch_wordpress_by_slug_rejects_invalid_host_or_empty_slug_without_network(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let processor = make_processor(pool);
        let media = MediaStore {
            dir: PathBuf::from("/tmp/vb-test-unused-media"),
            url_prefix: "/unused".to_string(),
        };
        let options = ContentImportOptions {
            convert_footnotes_to_endnotes: false,
            shift_headings_up: false,
            convert_links: false,
            import_author_names: false,
            person_project_id: None,
        };

        let bad_host = processor
            .fetch_wordpress(
                &WordpressPostLocation::WordPressBySlug {
                    host: "not a host".to_string(),
                    slug: "post".to_string(),
                },
                &media,
                options,
            )
            .await;
        assert!(matches!(
            bad_host,
            Err(ImportError::WordPressApiError(
                WordpressAPIError::InvalidURL
            ))
        ));

        let empty_slug = processor
            .fetch_wordpress(
                &WordpressPostLocation::WordPressBySlug {
                    host: "example.org".to_string(),
                    slug: "   ".to_string(),
                },
                &media,
                options,
            )
            .await;
        assert!(matches!(
            empty_slug,
            Err(ImportError::WordPressApiError(
                WordpressAPIError::InvalidURL
            ))
        ));
        Ok(())
    }

    #[sqlx::test]
    async fn building_a_section_in_memory_persists_nothing(pool: PgPool) -> sqlx::Result<()> {
        let processor = make_processor(pool.clone());
        let media = MediaStore {
            dir: PathBuf::from("/tmp/vb-test-unused-media"),
            url_prefix: "/unused".to_string(),
        };
        let imported = processor
            .build_section_from_html(
                empty_section(),
                "<p>Hello</p>".to_string(),
                &media,
                extract_wp_footnotes,
                false,
                false,
                false,
            )
            .await
            .unwrap();

        assert!(!imported.section.content.is_empty());
        let decoded = decode_yjs_content(&imported.section.content).unwrap();
        assert_eq!(first_paragraph_text(&decoded), "Hello");
        let sections = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM project_sections")
            .fetch_one(&pool)
            .await?;
        assert_eq!(sections, 0);
        Ok(())
    }

    fn test_post(tags: Vec<usize>, tags_resolved: Option<Vec<&str>>) -> Post {
        let mut post: Post = serde_json::from_value(serde_json::json!({
            "date_gmt": "2024-01-02T03:04:05",
            "id": 1,
            "link": "https://example.org/post",
            "modified_gmt": "2024-01-03T03:04:05",
            "slug": "post",
            "type": "post",
            "title": {"rendered": "Title"},
            "content": {"rendered": "<p>Hello</p>"},
            "excerpt": {"rendered": ""},
            "author": 1,
            "featured_media": 0,
            "categories": [],
            "tags": tags,
        }))
        .unwrap();
        post.tags_resolved = tags_resolved.map(|t| t.into_iter().map(String::from).collect());
        post
    }

    async fn build_test_post(pool: &PgPool, post: Post) -> ImportedSection {
        make_processor(pool.clone())
            .build_wp_post(
                post,
                &MediaStore {
                    dir: PathBuf::from("/tmp/vb-test-unused-media"),
                    url_prefix: "/unused".to_string(),
                },
                false,
                false,
                false,
                vec![],
                vec![],
            )
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn resolved_wp_tags_are_stored_as_decoded_string_list(pool: PgPool) -> sqlx::Result<()> {
        let post = test_post(vec![3, 7], Some(vec!["Rule of Law", "Recht &amp; Politik"]));
        let imported = build_test_post(&pool, post).await;

        let fields = &imported.section.metadata.custom_fields;
        assert_eq!(fields["wp_tags"], serde_json::json!([3, 7]));
        assert_eq!(
            fields["wp_tags_resolved"],
            serde_json::json!(["Rule of Law", "Recht & Politik"])
        );
        Ok(())
    }

    #[sqlx::test]
    async fn wp_tags_resolved_is_omitted_when_tags_were_not_resolved(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let post = test_post(vec![3], None);
        let imported = build_test_post(&pool, post).await;

        let fields = &imported.section.metadata.custom_fields;
        assert_eq!(fields["wp_tags"], serde_json::json!([3]));
        assert!(!fields.contains_key("wp_tags_resolved"));
        Ok(())
    }

    /// Live test against verfassungsblog.de. Requires network access.
    #[tokio::test]
    async fn add_resolved_tags_resolves_ids_of_a_real_post() {
        let api = WordpressAPI::new("verfassungsblog.de".to_string()).unwrap();
        let mut post = api.get_post(79100).await.unwrap();
        post.tags_resolved = None;
        api.add_resolved_tags(&mut post).await.unwrap();

        if post.tags.is_empty() {
            assert!(post.tags_resolved.is_none());
        } else {
            let resolved = post.tags_resolved.expect("tags should be resolved");
            // WordPress can list tag ids whose term no longer exists (e.g. 11547 on this
            // post); `/tags?post=` doesn't return those, so there can be fewer names than ids.
            assert!(!resolved.is_empty());
            assert!(resolved.len() <= post.tags.len());
            assert!(resolved.iter().all(|name| !name.trim().is_empty()));
        }
    }

    #[sqlx::test]
    async fn unsupported_span_wrapper_is_unwrapped_keeping_its_text(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        // Regression: the editor drops `<span>` together with its content, so the importer
        // must unwrap spans and keep the text (here the "EN-US" span text must survive).
        let blocks = import_wp_blocks(
            &pool,
            r#"<p><i><span lang="EN-US">We</span></i> thank <span class="x">Ana</span>.</p>"#,
        )
        .await;
        let text = first_paragraph_text(&blocks);
        assert!(
            !text.contains("<span"),
            "span should be unwrapped, got: {text}"
        );
        assert!(
            text.contains("<i>We</i>"),
            "italic text must be kept, got: {text}"
        );
        assert!(text.contains("Ana"), "span text must be kept, got: {text}");
        Ok(())
    }

    #[sqlx::test]
    async fn script_tags_are_dropped_with_their_content(pool: PgPool) -> sqlx::Result<()> {
        let blocks = import_wp_blocks(&pool, r#"<p>a<script>alert('x')</script>b</p>"#).await;
        let text = first_paragraph_text(&blocks);
        assert_eq!(text, "ab");
        assert!(!text.contains("alert"));
        assert!(!text.contains("script"));
        Ok(())
    }

    #[sqlx::test]
    async fn data_and_event_and_nonstandard_attributes_are_stripped(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let blocks = import_wp_blocks(
            &pool,
            r#"<p><a href="https://x.example" data-foo="1" onclick="evil()" rel="nofollow" title="T">l</a></p>"#,
        )
        .await;
        let text = first_paragraph_text(&blocks);
        assert!(
            text.contains("href=\"https://x.example\""),
            "href kept, got: {text}"
        );
        assert!(
            text.contains("title=\"T\""),
            "standard title kept, got: {text}"
        );
        assert!(!text.contains("data-foo"), "data-* stripped, got: {text}");
        assert!(
            !text.contains("onclick"),
            "event handler stripped, got: {text}"
        );
        assert!(
            !text.contains("rel="),
            "non-standard attr stripped, got: {text}"
        );
        Ok(())
    }

    #[sqlx::test]
    async fn embedded_and_form_elements_are_reduced_to_text(pool: PgPool) -> sqlx::Result<()> {
        let blocks = import_wp_blocks(
            &pool,
            r#"<p>before <button onclick="x">Click me</button> mid <iframe src="https://y">frame</iframe> end</p>"#,
        )
        .await;
        let text = first_paragraph_text(&blocks);
        assert!(
            !text.contains("<button"),
            "form element stripped, got: {text}"
        );
        assert!(
            !text.contains("<iframe"),
            "embedded element stripped, got: {text}"
        );
        assert!(text.contains("Click me"), "button text kept, got: {text}");
        assert!(text.contains("frame"), "iframe text kept, got: {text}");
        Ok(())
    }

    #[sqlx::test]
    async fn video_element_becomes_raw_block_linking_the_source(pool: PgPool) -> sqlx::Result<()> {
        // `.invalid` never resolves, so the download fails fast and we fall back to the
        // original URL — the block is still produced and links the (external) source.
        let blocks = import_wp_blocks(
            &pool,
            r#"<video src="https://nonexistent.invalid/clip.mp4"></video>"#,
        )
        .await;
        assert_eq!(blocks.len(), 1);
        let BlockData::Raw { html } = &blocks[0].data else {
            panic!("expected raw block, got {:?}", blocks[0].data);
        };
        assert!(html.contains("<video controls"), "got: {html}");
        assert!(
            html.contains("clip.mp4"),
            "source must be linked, got: {html}"
        );
        Ok(())
    }

    #[test]
    fn inline_image_src_is_rewritten_to_downloaded_url() {
        // An inline <img> whose source was downloaded must reference the project-local copy,
        // not the original external URL.
        let dom = parse_dom(r#"<p><img src="https://cdn.example/x.png"></p>"#);
        let top = top_level_nodes(&dom);
        let p = top.first().unwrap();

        let link_map = HashMap::new();
        let mut media_map = HashMap::new();
        media_map.insert(
            "https://cdn.example/x.png".to_string(),
            (
                "/api/projects/abc/uploads/f.png".to_string(),
                "f.png".to_string(),
            ),
        );
        let ctx = Ctx {
            footnotes: None,
            endnotes: false,
            link_map: &link_map,
            media_map: &media_map,
            keep_structural: false,
        };

        let html = serialize_children(p, &ctx);
        assert!(
            html.contains(r#"src="/api/projects/abc/uploads/f.png""#),
            "inline img must point at the downloaded copy, got: {html}"
        );
        assert!(
            !html.contains("cdn.example"),
            "external src must be replaced, got: {html}"
        );
    }

    #[sqlx::test]
    async fn whitespace_around_text_only_element_is_preserved(pool: PgPool) -> sqlx::Result<()> {
        // The space between a reduced-to-text <button> and the following inline element must
        // survive so words are not joined.
        let blocks = import_wp_blocks(&pool, r#"<p>a <button>b</button> <i>c</i></p>"#).await;
        let text = first_paragraph_text(&blocks);
        assert!(
            text.contains("b <i>c</i>"),
            "space after text-only element must survive, got: {text}"
        );
        Ok(())
    }

    /// Live integration test against verfassungsblog.de. Requires network access.
    #[sqlx::test]
    async fn wp_import_real_verfassungsblog_post_produces_sanitized_blocks(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let data_dir = format!("/tmp/vb_import_test_{}", Uuid::new_v4());
        let mut settings = dummy_settings();
        settings.data_path = data_dir.clone();
        let processor = ImportProcessor {
            settings: settings.clone(),
            pool: pool.clone(),
            collab: Arc::default(),
            job_queue: RwLock::new(VecDeque::new()),
            job_archive: RwLock::new(HashMap::new()),
        };

        let api = WordpressAPI::new("verfassungsblog.de".to_string()).unwrap();
        let post = api.get_post(79100).await.unwrap();

        processor
            .import_wp_post(post, project_id, false, false, false, vec![])
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &settings, project_id).await;
        assert!(!blocks.is_empty(), "expected imported content blocks");

        for block in &blocks {
            match &block.data {
                BlockData::Paragraph { text } | BlockData::Heading { text, .. } => {
                    assert!(!text.contains("<script"), "script leaked: {text}");
                    assert!(!text.contains("onclick"), "event handler leaked: {text}");
                    assert!(!text.contains("<iframe"), "embedded element leaked: {text}");
                    assert!(!text.contains("data-"), "data attribute leaked: {text}");
                }
                BlockData::Image { file, .. } => {
                    // Downloaded media is referenced via the project uploads path; a failed
                    // download falls back to the original absolute URL.
                    assert!(
                        file.url.starts_with("/api/projects/") || file.url.starts_with("http"),
                        "unexpected image url: {}",
                        file.url
                    );
                }
                _ => {}
            }
        }

        let _ = std::fs::remove_dir_all(&data_dir);
        Ok(())
    }

    #[sqlx::test]
    async fn import_produces_yrs_content_that_decodes_back_to_blocks(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());
        let section = empty_section();

        processor
            .import_html_from_wp(
                section,
                "<h2>H</h2><p>P</p>".to_string(),
                project_id,
                false,
                true,
                false,
            )
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;
        assert_eq!(blocks.len(), 2);
        assert!(matches!(blocks[0].data, BlockData::Heading { .. }));
        if let BlockData::Heading { level, .. } = blocks[0].data {
            assert_eq!(level, 1); // shifted up from h2
        }
        Ok(())
    }

    #[sqlx::test]
    async fn ul_is_converted_to_list_block_and_css_classes_are_copied(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());

        let html = r#"<ul class="my-list"><li>One</li><li><em>Two</em></li></ul>"#.to_string();

        processor
            .import_html_from_pandoc(
                html,
                &processor
                    .resolve_destination(project_id.into())
                    .await
                    .unwrap(),
                false,
                false,
                false,
            )
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].css_classes, vec!["my-list".to_string()]);

        let BlockData::List { style, items } = &blocks[0].data else {
            panic!("expected list");
        };
        assert_eq!(style, "unordered");
        assert_eq!(items.len(), 2);
        assert!(items[0].contains("One"));
        assert!(items[1].contains("Two"));

        // Verify UUID
        uuid::Uuid::parse_str(&blocks[0].id).expect("Block ID should be a valid UUID");
        Ok(())
    }

    #[sqlx::test]
    async fn blockquote_is_converted_to_quote_block(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());

        let html = r#"<blockquote class="q">Hello <em>world</em></blockquote>"#.to_string();

        processor
            .import_html_from_pandoc(
                html,
                &processor
                    .resolve_destination(project_id.into())
                    .await
                    .unwrap(),
                false,
                false,
                false,
            )
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].css_classes, vec!["q".to_string()]);

        let BlockData::Quote {
            text,
            caption,
            alignment,
        } = &blocks[0].data
        else {
            panic!("expected quote");
        };
        assert!(text.contains("Hello"));
        assert!(text.contains("<em>world</em>"));
        assert_eq!(caption, "");
        assert_eq!(alignment, "left");

        // Verify UUID
        uuid::Uuid::parse_str(&blocks[0].id).expect("Block ID should be a valid UUID");
        Ok(())
    }

    #[sqlx::test]
    async fn figure_img_is_converted_to_image_block_with_caption(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());

        let html = r#"
<figure class="img">
  <img src="https://example.com/path/pic.png?x=1" />
  <figcaption>Cap</figcaption>
</figure>
"#
        .to_string();

        processor
            .import_html_from_pandoc(
                html,
                &processor
                    .resolve_destination(project_id.into())
                    .await
                    .unwrap(),
                false,
                false,
                false,
            )
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].css_classes, vec!["img".to_string()]);

        let BlockData::Image { file, caption, .. } = &blocks[0].data else {
            panic!("expected image");
        };
        assert_eq!(file.url, "https://example.com/path/pic.png?x=1");
        assert_eq!(file.filename, "pic.png");
        assert_eq!(caption.as_deref(), Some("Cap"));

        // Verify UUID
        uuid::Uuid::parse_str(&blocks[0].id).expect("Block ID should be a valid UUID");
        Ok(())
    }

    #[sqlx::test]
    async fn img_inside_paragraph_is_split_into_its_own_image_block(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let processor = make_processor(pool.clone());

        // Text before and after the image, plus a linked image, all inside one <p>.
        let html = r#"
<p>Intro text <img src="https://example.com/inline.png" /> and trailing text.</p>
<p><a href="https://example.com/full.png"><img src="https://example.com/linked.png" /></a></p>
"#
        .to_string();

        processor
            .import_html_from_pandoc(
                html,
                &processor
                    .resolve_destination(project_id.into())
                    .await
                    .unwrap(),
                false,
                false,
                false,
            )
            .await
            .unwrap();

        let blocks = imported_blocks(&pool, &processor.settings, project_id).await;

        // First <p> -> paragraph, image, paragraph. Second <p> -> a single image block.
        assert_eq!(blocks.len(), 4);

        let BlockData::Paragraph { text } = &blocks[0].data else {
            panic!("expected leading paragraph, got {:?}", blocks[0].data);
        };
        assert_eq!(text, "Intro text");

        let BlockData::Image { file, .. } = &blocks[1].data else {
            panic!("expected image block, got {:?}", blocks[1].data);
        };
        assert_eq!(file.url, "https://example.com/inline.png");

        let BlockData::Paragraph { text } = &blocks[2].data else {
            panic!("expected trailing paragraph, got {:?}", blocks[2].data);
        };
        assert_eq!(text, "and trailing text.");

        let BlockData::Image { file, .. } = &blocks[3].data else {
            panic!("expected linked-image block, got {:?}", blocks[3].data);
        };
        assert_eq!(file.url, "https://example.com/linked.png");
        Ok(())
    }

    #[sqlx::test]
    async fn wp_leading_alignleft_image_in_paragraph_becomes_image_block(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        // A WordPress `alignleft` image is emitted as the first child of a `<p>`, directly
        // followed by the body text (with a large `srcset`). The image must be split out into
        // its own Image block instead of being flattened into the paragraph as inline `<img>`
        // markup (which the editor cannot render).
        let html = r#"<p><img decoding="async" class="size-medium wp-image-105086 alignleft" src="https://verfassungsblog.de/wp-content/uploads/2026/07/DE_Ferrante-184x300.jpg" alt="" width="184" height="300" srcset="https://verfassungsblog.de/wp-content/uploads/2026/07/DE_Ferrante-92x150.jpg 92w, https://verfassungsblog.de/wp-content/uploads/2026/07/DE_Ferrante-184x300.jpg 184w, https://verfassungsblog.de/wp-content/uploads/2026/07/DE_Ferrante-200x327.jpg 200w, https://verfassungsblog.de/wp-content/uploads/2026/07/DE_Ferrante-400x654.jpg 400w, https://verfassungsblog.de/wp-content/uploads/2026/07/DE_Ferrante-scaled.jpg 1567w" sizes="(max-width: 184px) 100vw, 184px">Daran dachte ich nicht. Ich griff zu.</p>"#;

        let blocks = import_wp_blocks(&pool, html).await;

        assert_eq!(
            blocks.len(),
            2,
            "expected an image block and a paragraph, got {blocks:?}"
        );

        let BlockData::Image { file, .. } = &blocks[0].data else {
            panic!("expected leading image block, got {:?}", blocks[0].data);
        };
        // The downloaded copy is referenced via the uploads path; a failed download falls back
        // to the original absolute URL.
        assert!(
            file.url.starts_with("/api/projects/") || file.url.starts_with("http"),
            "unexpected image url: {}",
            file.url
        );

        let BlockData::Paragraph { text } = &blocks[1].data else {
            panic!("expected trailing paragraph, got {:?}", blocks[1].data);
        };
        assert_eq!(text, "Daran dachte ich nicht. Ich griff zu.");
        assert!(
            !text.contains("<img"),
            "image must not remain inline, got: {text}"
        );
        Ok(())
    }

    #[test]
    fn bibliography_collects_transitive_parents() {
        // child -> parent
        let mut parent = hayagriva::Entry::new("parent", hayagriva::types::EntryType::Book);
        parent.set_title("Parent".to_string().into());

        let mut child = hayagriva::Entry::new("child", hayagriva::types::EntryType::Article);
        child.set_title("Child".to_string().into());
        child.set_parents(vec![parent.clone()]);

        let collected = ImportProcessor::collect_bib_entries_with_parents(vec![child.clone()]);
        assert!(collected.contains_key("child"));
        assert!(collected.contains_key("parent"));
        assert_eq!(collected.len(), 2);
        assert_eq!(collected.get("child").unwrap().parents().len(), 1);
        assert_eq!(collected.get("child").unwrap().parents()[0].key(), "parent");
    }

    #[test]
    fn bibliography_entry_cannot_be_its_own_parent() {
        let mut entry = hayagriva::Entry::new("self_parent", hayagriva::types::EntryType::Book);
        entry.set_title("Self Parent".to_string().into());
        // In some cases hayagriva might allow this or we might get it from somewhere else
        entry.set_parents(vec![entry.clone()]);

        let entries = vec![entry];
        let by_key = ImportProcessor::collect_bib_entries_with_parents(entries);

        let mut uuid_map: HashMap<String, uuid::Uuid> = HashMap::new();
        for key in by_key.keys() {
            uuid_map.insert(key.clone(), uuid::Uuid::new_v4());
        }

        for (key, entry) in by_key.iter() {
            let mut converted = BibEntryV3::from(entry);
            let entry_uuid = *uuid_map.get(key).unwrap();
            converted.key = entry_uuid;
            converted.parents = entry
                .parents()
                .iter()
                .filter_map(|p| uuid_map.get(p.key()).copied())
                .filter(|&p_uuid| p_uuid != entry_uuid) // THIS IS WHAT WE WANT TO TEST/FIX
                .collect();

            assert!(
                converted.parents.is_empty(),
                "Entry should not have itself as a parent"
            );
        }
    }

    #[test]
    fn convert_links_with_parents_preserves_parents() {
        let mut bibliography = Bibliography::new();

        let mut parent = hayagriva::Entry::new("parent", hayagriva::types::EntryType::Book);
        parent.set_title("Parent".to_string().into());

        let mut child = hayagriva::Entry::new("child", hayagriva::types::EntryType::Article);
        child.set_title("Child".to_string().into());
        child.set_parents(vec![parent.clone()]);

        let entries = vec![child, parent];

        // Simulating the block in convert_link_to_citation where a link resolves to entries
        let main_entry = entries.first().unwrap();
        let main_key = main_entry.key().to_string();
        let by_key = ImportProcessor::collect_bib_entries_with_parents(entries);

        let mut uuid_map: HashMap<String, uuid::Uuid> = HashMap::new();
        for key in by_key.keys() {
            uuid_map.insert(key.clone(), uuid::Uuid::new_v4());
        }

        let main_uuid = *uuid_map.get(&main_key).unwrap();

        for (key, entry) in by_key.iter() {
            let mut converted = BibEntryV3::from(entry);
            converted.key = *uuid_map.get(key).unwrap();
            converted.parents = entry
                .parents()
                .iter()
                .filter_map(|p| uuid_map.get(p.key()).copied())
                .collect();

            bibliography.add_entry(converted);
        }

        assert_eq!(bibliography.entries.len(), 2);

        let child_entry_v3 = match bibliography
            .entries
            .get(&main_uuid)
            .expect("Child entry missing")
        {
            crate::storage::project_storage::current::BibEntryOrFolder::BibEntry(be) => be,
            _ => panic!("Expected BibEntry, found folder"),
        };

        assert_eq!(child_entry_v3.parents.len(), 1);

        let parent_uuid = child_entry_v3.parents[0];
        assert!(bibliography.entries.contains_key(&parent_uuid));
        let parent_entry_v3 = match bibliography.entries.get(&parent_uuid).unwrap() {
            crate::storage::project_storage::current::BibEntryOrFolder::BibEntry(be) => be,
            _ => panic!("Expected BibEntry, found folder"),
        };
        assert_eq!(parent_entry_v3.title.as_ref().unwrap().value, "Parent");
    }
}

#[cfg(test)]
mod author_helper_tests {
    use super::{html_to_plain_text, split_name};

    #[test]
    fn splits_names_at_last_whitespace() {
        assert_eq!(
            split_name("Anna Maria Müller"),
            (Some("Anna Maria".to_string()), "Müller".to_string())
        );
        assert_eq!(split_name("Cher"), (None, "Cher".to_string()));
    }

    #[test]
    fn keeps_particles_and_suffixes_with_last_name() {
        assert_eq!(
            split_name("Ludwig van Beethoven"),
            (Some("Ludwig".to_string()), "van Beethoven".to_string())
        );
        assert_eq!(
            split_name("Karl-Theodor zu Guttenberg"),
            (
                Some("Karl-Theodor".to_string()),
                "zu Guttenberg".to_string()
            )
        );
        assert_eq!(
            split_name("Martin Luther King Jr."),
            (Some("Martin Luther".to_string()), "King Jr.".to_string())
        );
        assert_eq!(
            split_name("von Beethoven"),
            (Some("von".to_string()), "Beethoven".to_string())
        );
        assert_eq!(
            split_name("King Jr."),
            (Some("King".to_string()), "Jr.".to_string())
        );
    }

    #[test]
    fn strips_html_from_bios() {
        assert_eq!(
            html_to_plain_text("<p>Prof. <b>Dr.</b> A &amp; B&#8217;s bio</p><p>Second</p>"),
            "Prof. Dr. A & B’s bio\nSecond"
        );
        assert_eq!(html_to_plain_text("AT&T"), "AT&T");
        assert_eq!(
            html_to_plain_text("Wien &ndash; K&ouml;ln&hellip; &#x41;"),
            "Wien – Köln… A"
        );
        assert_eq!(
            html_to_plain_text("Preis < 5 und x > 3"),
            "Preis < 5 und x > 3"
        );
        assert_eq!(html_to_plain_text("a<!-- x > y -->b<br/>c"), "ab\nc");
        assert_eq!(html_to_plain_text("a&lt;b and c&gt;d"), "a<b and c>d");
        assert_eq!(
            html_to_plain_text("x<script>alert(1)</script><style>p{}</style>y"),
            "xy"
        );
    }
}
