//! Rendering of the bibliography of a project into citations

use crate::storage::project_storage::current::Bibliography;
use crate::utils::csl::CslData;
use hayagriva::citationberg::LocaleCode;
use hayagriva::{BibliographyDriver, BibliographyRequest, CitationItem, CitationRequest};
use std::collections::HashMap;

/// Renders every entry of `bibliography` as HTML citation, keyed by citation key, with the CSL
/// style `style` (the first available style if `None` or unknown) and the locale `locale`
/// (`en-us` if `None`).
pub fn render_citations(
    bibliography: &Bibliography,
    style: Option<&str>,
    locale: Option<&str>,
    csl_data: &CslData,
) -> HashMap<String, String> {
    //TODO: remove unused citation entrys to avoid bibliography entries with no citations
    let mut driver: BibliographyDriver<hayagriva::Entry> = BibliographyDriver::new();
    let mut res = HashMap::new();

    let mut keys = Vec::new();
    let mut library = hayagriva::Library::new();
    for key in bibliography.entries.keys() {
        if let Some(entry) = bibliography.get_entry_as_hayagriva(key) {
            library.push(&entry);
            keys.push(key.to_string());
        }
    }

    let mut items = Vec::new();
    for entry in library.iter() {
        items.push(CitationItem::with_entry(entry));
    }

    let first_style = || {
        csl_data
            .styles
            .iter()
            .next()
            .expect("No CSL styles found")
            .1
    };
    let style = match style {
        None => first_style(),
        Some(style) => match csl_data.styles.get(style) {
            None => {
                eprintln!(
                    "Couldn't find CSL style with id {}, using first csl style",
                    style
                );
                first_style()
            }
            Some(style) => style,
        },
    };

    for entry in items {
        driver.citation(CitationRequest::from_items(
            vec![entry],
            style,
            csl_data.locales.as_slice(),
        ));
    }

    let csl_locale = LocaleCode(locale.unwrap_or("en-us").to_string());

    let result = driver.finish(BibliographyRequest {
        style,
        locale: Some(csl_locale),
        locale_files: csl_data.locales.as_slice(),
    });

    for (i, citation) in result.citations.iter().enumerate() {
        if let Some(key) = keys.get(i) {
            // Render citation explicitly as HTML using Hayagriva's writer
            let mut content = String::new();
            if let Err(e) = citation
                .citation
                .write_buf(&mut content, hayagriva::BufWriteFormat::Html)
            {
                eprintln!("Failed to render citation as HTML for key {}: {}", key, e);
            }
            res.insert(key.clone(), content);
        } else {
            eprintln!(
                "Citation with index {} has no corresponding bibliography entry",
                i
            );
        }
    }
    res
}
