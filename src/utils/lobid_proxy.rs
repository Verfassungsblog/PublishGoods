use crate::utils::api_helpers::APIResult;

/// lobid type names of the GND entity types (`templates_editor::template::GndEntityType`, in
/// snake case)
fn lobid_type(entity_type: &str) -> Option<&'static str> {
    Some(match entity_type {
        "person" => "Person",
        "corporate_body" => "CorporateBody",
        "conference_or_event" => "ConferenceOrEvent",
        "place_or_geographic_name" => "PlaceOrGeographicName",
        "subject_heading" => "SubjectHeading",
        "work" => "Work",
        "family" => "Family",
        _ => return None,
    })
}

/// The lobid filter restricting a search to the comma separated entity `types`, `None` for all
fn type_filter(types: Option<&str>) -> Option<String> {
    let types: Vec<String> = types?
        .split(',')
        .filter_map(lobid_type)
        .map(|name| format!("type:{name}"))
        .collect();
    (!types.is_empty()).then(|| types.join(" OR "))
}

/// Search lobid GND API (https://lobid.org/gnd/api), optionally only entities of the comma
/// separated `types` (e.g. `subject_heading,person`)
#[get("/api/gnd?<q>&<types>")]
pub async fn search_gnd(q: String, types: Option<String>) -> APIResult<serde_json::Value> {
    let mut query = vec![("q", q), ("format", "json:preferredName".to_string())];
    if let Some(filter) = type_filter(types.as_deref()) {
        query.push(("filter", filter));
    }
    let resp = crate::import::http_client()
        .get("https://lobid.org/gnd/search")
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
