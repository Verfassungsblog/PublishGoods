use crate::db::repositories::{bibliography, projects, templates};
use crate::permissions::AuthorizedProject;
use crate::settings::Settings;
use crate::storage::project_storage::current::Bibliography;
use crate::utils::api_helpers::{APIResponse, APIResult};
use crate::utils::csl::{list_available_locales, list_available_styles};
use rocket::State;
use rocket::form::validate::Contains;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// Return struct for ['get_project'].
/// Similar to ['crate::storage::project_storage::ProjectData'] but some fields are only Some if specified in extend
#[derive(Debug, Serialize, Deserialize)]
pub struct APIProjectData {
    /// Project uuid
    pub project_id: uuid::Uuid,
    /// Project Title
    pub name: String,
    /// Project Description
    pub description: Option<String>,
    /// Id for the ProjectTemplate
    pub template_id: Option<uuid::Uuid>,
    /// Optionally extended ProjectTemplate
    pub template_extended: Option<templates::Template>,
    /// Optionally extended Bibliography
    pub bibliography: Option<Bibliography>,
    /// Optionally extended available CSL styles
    pub available_csl_styles: Option<Vec<String>>,
    /// Optionally extended available CSL locales
    pub available_csl_locales: Option<Vec<String>>,
}

/// Fetches core project fields (title, description, template id) and, based on the
/// comma-separated `extend` query parameter, optionally attaches the template, the
/// bibliography and the available CSL styles/locales. The content of the project is read
/// through the views API (`api::views`).
#[get("/api/projects/<_>?<extend>")]
pub async fn get_project(
    extend: Option<String>,
    auth: AuthorizedProject,
    settings: &State<Settings>,
    pool: &State<PgPool>,
) -> APIResult<APIProjectData> {
    let project_id = auth.id;
    let pool = pool.inner();

    let title = projects::get_title(pool, project_id).await?;
    let description = projects::get_description(pool, project_id).await?;
    // only a template of the project's own team is exposed (and used for rendering)
    let template_id = projects::get_usable_template_id(pool, project_id).await?;

    let mut api_response = APIProjectData {
        project_id,
        name: title,
        description,
        template_id,
        template_extended: None,
        bibliography: None,
        available_csl_styles: None,
        available_csl_locales: None,
    };

    if let Some(extend) = extend {
        let parts = extend.split(",").collect::<Vec<&str>>();
        if parts.contains("template")
            && let Some(template_id) = template_id
        {
            api_response.template_extended = Some(templates::get(pool, template_id).await?);
        }
        if parts.contains("bibliography") {
            api_response.bibliography =
                Some(bibliography::get_all_for_project(pool, project_id).await?);
        }
        if parts.contains("available_csl_styles") {
            api_response.available_csl_styles = Some(list_available_styles(settings).await?);
        }
        if parts.contains("available_csl_locales") {
            api_response.available_csl_locales = Some(list_available_locales(settings).await?);
        }
    }

    Ok(APIResponse::from(api_response))
}

/// Genuine runtime coverage (not just compile-checking) of the sqlx cutover's most
/// cross-cutting read/write handlers: `Session` guard + `State<PgPool>` wiring +
/// `get.rs`'s multi-repo assembly + `patch.rs`'s targeted-update logic, all exercised over
/// real HTTP through a `rocket::local::asynchronous::Client` (mirrors `session::login`'s
/// integration tests).
#[cfg(test)]
pub(crate) mod integration_tests {
    use super::*;
    use crate::db::repositories::{bibliography, users};
    use crate::projects::api::patch::{PatchProjectData, patch_project};
    use crate::session::session_storage::SessionStorage;
    use crate::settings::{ExportServer, Settings};
    use crate::storage::BibEntryV3;
    use crate::storage::project_storage::current::BibEntryOrFolder;
    use argon2::Argon2;
    use argon2::password_hash::{PasswordHasher, SaltString, rand_core::OsRng};
    use hayagriva::types::EntryType;
    use rocket::http::{ContentType, Status};
    use rocket::local::asynchronous::Client;
    use rocket_dyn_templates::Template;
    use uuid::Uuid;

    pub(crate) fn dummy_settings() -> Settings {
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

    async fn test_client(pool: PgPool) -> Client {
        // Force the debug profile so Rocket doesn't demand a configured secret_key, which it
        // otherwise requires outside the debug profile (e.g. when tests are built with
        // `cargo test --release`).
        let figment = rocket::Config::figment().select(rocket::Config::DEBUG_PROFILE);
        let rocket = rocket::custom(figment)
            .manage(pool)
            .manage(dummy_settings())
            .manage(SessionStorage::new())
            .manage(std::sync::Arc::new(
                crate::projects::collab::CollabManager::default(),
            ))
            .attach(Template::fairing())
            .mount(
                "/",
                routes![
                    crate::session::login::login_page,
                    crate::session::login::process_login_form,
                    get_project,
                    patch_project
                ],
            );
        Client::tracked(rocket).await.unwrap()
    }

    /// Logs in as a freshly-created user and returns an authenticated client, mirroring how a
    /// real browser session would carry the private session cookie across requests.
    async fn authenticated_client(pool: &PgPool) -> Client {
        let team_id = users::ensure_default_team(pool).await.unwrap();
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default()
            .hash_password(b"correct horse", &salt)
            .unwrap()
            .to_string();
        users::insert(pool, "reader@example.com", "Reader", &hash, team_id)
            .await
            .unwrap();

        let client = test_client(pool.clone()).await;
        {
            let response = client
                .post("/login")
                .header(ContentType::Form)
                .body("email=reader%40example.com&password=correct+horse")
                .dispatch()
                .await;
            assert_eq!(response.status(), Status::SeeOther);
        }
        client
    }

    async fn seed_project(pool: &PgPool) -> Uuid {
        let team_id = users::ensure_default_team(pool).await.unwrap();
        let project_id = Uuid::new_v4();
        projects::insert(
            pool,
            project_id,
            "Original Title",
            None,
            None,
            None,
            team_id,
        )
        .await
        .unwrap();

        let entry = BibEntryV3 {
            key: Uuid::new_v4(),
            entry_type: EntryType::Article,
            title: None,
            authors: vec![],
            date: None,
            editors: vec![],
            affiliated: vec![],
            publisher: None,
            location: None,
            organization: None,
            issue: None,
            volume: None,
            volume_total: None,
            edition: None,
            page_range: None,
            page_total: None,
            time_range: None,
            runtime: None,
            url: None,
            serial_numbers: None,
            language: None,
            archive: None,
            archive_location: None,
            call_number: None,
            note: None,
            abstractt: None,
            genre: None,
            parents: vec![],
        };
        bibliography::insert(pool, project_id, &BibEntryOrFolder::BibEntry(entry))
            .await
            .unwrap();

        project_id
    }

    #[sqlx::test]
    async fn get_project_assembles_the_bibliography_over_http(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let client = authenticated_client(&pool).await;

        let response = client
            .get(format!("/api/projects/{}?extend=bibliography", project_id))
            .dispatch()
            .await;

        assert_eq!(response.status(), Status::Ok);
        let body: serde_json::Value =
            serde_json::from_str(&response.into_string().await.unwrap()).unwrap();
        let data = &body["data"];

        assert_eq!(data["name"], "Original Title");
        assert_eq!(
            data["bibliography"]["entries"].as_object().unwrap().len(),
            1
        );
        Ok(())
    }

    #[sqlx::test]
    async fn patch_then_get_round_trips_the_new_description(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let client = authenticated_client(&pool).await;

        let patch = PatchProjectData {
            description: Some(Some("Patched description".to_string())),
            template_id: None,
        };
        let patch_response = client
            .patch(format!("/api/projects/{}", project_id))
            .header(ContentType::JSON)
            .body(serde_json::to_string(&patch).unwrap())
            .dispatch()
            .await;
        assert_eq!(patch_response.status(), Status::Ok);

        let get_response = client
            .get(format!("/api/projects/{}", project_id))
            .dispatch()
            .await;
        let body: serde_json::Value =
            serde_json::from_str(&get_response.into_string().await.unwrap()).unwrap();
        assert_eq!(body["data"]["description"], "Patched description");
        Ok(())
    }
}
