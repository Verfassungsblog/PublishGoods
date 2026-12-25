use crate::session::session_guard::Session;
use crate::templates_editor::template::GndEntityType;
use crate::utils::api_helpers::APIResult;

/// The lobid filter restricting a search to the comma separated entity `types` (serde names of
/// [`GndEntityType`]), `None` for all. Unknown types are ignored.
fn type_filter(types: Option<&str>) -> Option<String> {
    let types: Vec<String> = types?
        .split(',')
        .filter_map(|name| {
            serde_json::from_value::<GndEntityType>(serde_json::Value::from(name)).ok()
        })
        .map(|entity_type| format!("type:{}", entity_type.lobid_name()))
        .collect();
    (!types.is_empty()).then(|| types.join(" OR "))
}

/// Search lobid GND API (https://lobid.org/gnd/api), optionally only entities of the comma
/// separated `types` (e.g. `subject_heading,person`). Only for logged in users, so the server
/// can't be used as an open proxy.
#[get("/api/gnd?<q>&<types>")]
pub async fn search_gnd(
    _session: Session,
    q: String,
    types: Option<String>,
) -> APIResult<serde_json::Value> {
    let mut query = vec![("q", q), ("format", "json:preferredName".to_string())];
    if let Some(filter) = type_filter(types.as_deref()) {
        query.push(("filter", filter));
    }
    let resp = crate::import::http_client()
        .get("https://lobid.org/gnd/search")
        // lobid rejects requests without a user agent
        .header(reqwest::header::USER_AGENT, "publishgoods")
        .query(&query)
        .send()
        .await?;
    Ok(resp.json::<serde_json::Value>().await?.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_by_entity_types() {
        assert_eq!(type_filter(None), None);
        assert_eq!(type_filter(Some("")), None);
        assert_eq!(
            type_filter(Some("subject_heading,person,unknown")),
            Some("type:SubjectHeading OR type:Person".to_string())
        );
    }
}
