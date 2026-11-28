use serde::Deserialize;
use serde_json::{Map, Value};
use worker::Method;

use crate::log;

use super::{
    Client,
    migrations::{BaseId, ColumnId, EditColumnRequest, TableId, edit_columns, list_tables},
};

// The column types whose values NocoDB displays and accepts as a wall-clock date and time.
const DATE_TIME_TYPES: &[&str] = &["DateTime", "CreatedTime", "LastModifiedTime"];

// These keys in a NocoDB column's `meta` configure the timezone the column is displayed and
// entered in. Our NocoDB fork honors them in the community edition. Without them, NocoDB uses the
// timezone of the user's browser.
const TIMEZONE_KEY: &str = "timezone";
const SAME_TIMEZONE_FOR_ALL_KEY: &str = "useSameTimezoneForAll";
const DISPLAY_TIMEZONE_KEY: &str = "isDisplayTimezone";

#[derive(Debug, Deserialize)]
struct ColumnInfo {
    id: ColumnId,
    title: Option<String>,
    uidt: Option<String>,
    #[serde(default)]
    meta: Value,
    #[serde(default)]
    system: Value,
}

impl ColumnInfo {
    fn is_system(&self) -> bool {
        // Depending on the database, NocoDB may return this as a boolean or as `0`/`1`.
        match &self.system {
            Value::Bool(value) => *value,
            Value::Number(value) => value.as_u64().is_some_and(|value| value != 0),
            _ => false,
        }
    }

    fn is_date_time(&self) -> bool {
        self.uidt
            .as_deref()
            .is_some_and(|uidt| DATE_TIME_TYPES.contains(&uidt))
    }

    fn meta(&self) -> Map<String, Value> {
        // Depending on the endpoint, NocoDB may return this as an object or as a JSON string.
        match &self.meta {
            Value::Object(meta) => meta.clone(),
            Value::String(meta) => serde_json::from_str(meta).unwrap_or_default(),
            _ => Map::new(),
        }
    }
}

#[worker::send]
async fn list_columns(client: &Client, table_id: &TableId) -> anyhow::Result<Vec<ColumnInfo>> {
    #[derive(Debug, Deserialize)]
    struct GetTableMetadataResponse {
        columns: Vec<ColumnInfo>,
    }

    Ok(client
        .build_request_v2(Method::Get, &format!("/meta/tables/{table_id}"))
        .fetch::<GetTableMetadataResponse>()
        .await?
        .columns)
}

// Return a copy of a column's `meta` with the timezone set, or with it removed if `timezone` is
// `None`, leaving every other key as-is.
fn meta_with_timezone(meta: &Map<String, Value>, timezone: Option<&str>) -> Map<String, Value> {
    let mut meta = meta.clone();

    match timezone {
        Some(timezone) => {
            meta.insert(TIMEZONE_KEY.to_string(), Value::from(timezone));
            meta.insert(SAME_TIMEZONE_FOR_ALL_KEY.to_string(), Value::from(true));
            meta.insert(DISPLAY_TIMEZONE_KEY.to_string(), Value::from(true));
        }
        None => {
            meta.remove(TIMEZONE_KEY);
            meta.remove(SAME_TIMEZONE_FOR_ALL_KEY);
            meta.remove(DISPLAY_TIMEZONE_KEY);
        }
    }

    meta
}

// Set the timezone NocoDB displays and accepts date/time columns in to the environment's
// configured timezone, or to the user's browser timezone if `timezone` is `None`.
//
// This applies to every user-facing date/time column in the base, including any columns added
// after the base was created. It only edits columns that are out of date, so it's cheap to call
// when nothing has changed.
#[worker::send]
pub async fn sync_column_timezones(
    client: &Client,
    base_id: &BaseId,
    timezone: Option<&str>,
    env: log::EnvRef<'_>,
) -> anyhow::Result<()> {
    let tables = list_tables(client, base_id).await?;

    for table in tables {
        let columns = list_columns(client, &table.id).await?;

        let mut requests = Vec::new();

        for column in &columns {
            if column.is_system() || !column.is_date_time() {
                continue;
            }

            let current_meta = column.meta();
            let new_meta = meta_with_timezone(&current_meta, timezone);

            if new_meta == current_meta {
                continue;
            }

            // NocoDB replaces the column's `meta` wholesale. NocoDB may also drop the title of
            // `CreatedTime` and `LastModifiedTime` columns if it isn't included (see migration
            // `n03`).
            let mut body = serde_json::json!({ "meta": new_meta });
            if let Some(title) = &column.title {
                body["title"] = Value::from(title.as_str());
            }

            requests.push(EditColumnRequest {
                column_id: &column.id,
                body,
            });
        }

        edit_columns(client, requests, env.clone()).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => panic!("expected an object"),
        }
    }

    #[test]
    fn sets_timezone_and_keeps_other_keys() {
        let current = meta(serde_json::json!({
            "date_format": "DD MMM YYYY",
            "time_format": "HH:mm",
            "is12hrFormat": true,
        }));

        let updated = meta_with_timezone(&current, Some("America/New_York"));

        assert_eq!(
            Value::Object(updated),
            serde_json::json!({
                "date_format": "DD MMM YYYY",
                "time_format": "HH:mm",
                "is12hrFormat": true,
                "timezone": "America/New_York",
                "useSameTimezoneForAll": true,
                "isDisplayTimezone": true,
            })
        );
    }

    #[test]
    fn replaces_a_different_timezone() {
        let current = meta(serde_json::json!({
            "date_format": "DD MMM YYYY",
            "timezone": "Europe/London",
            "useSameTimezoneForAll": true,
            "isDisplayTimezone": false,
        }));

        let updated = meta_with_timezone(&current, Some("Asia/Tokyo"));

        assert_eq!(updated["timezone"], "Asia/Tokyo");
        assert_eq!(updated["isDisplayTimezone"], true);
        assert_eq!(updated["date_format"], "DD MMM YYYY");
    }

    #[test]
    fn removes_timezone_when_unset() {
        let current = meta(serde_json::json!({
            "date_format": "DD MMM YYYY",
            "timezone": "America/New_York",
            "useSameTimezoneForAll": true,
            "isDisplayTimezone": true,
        }));

        let updated = meta_with_timezone(&current, None);

        assert_eq!(
            Value::Object(updated),
            serde_json::json!({ "date_format": "DD MMM YYYY" })
        );
    }

    #[test]
    fn is_unchanged_when_already_in_sync() {
        let in_sync = meta_with_timezone(
            &meta(serde_json::json!({ "date_format": "DD MMM YYYY" })),
            Some("America/New_York"),
        );
        assert_eq!(
            meta_with_timezone(&in_sync, Some("America/New_York")),
            in_sync
        );

        let unset = meta(serde_json::json!({ "date_format": "DD MMM YYYY" }));
        assert_eq!(meta_with_timezone(&unset, None), unset);
    }

    #[test]
    fn parses_meta_and_system_in_either_form() {
        let column: ColumnInfo = serde_json::from_value(serde_json::json!({
            "id": "c1",
            "title": "Start Time",
            "uidt": "DateTime",
            "meta": "{\"date_format\":\"YYYY-MM-DD\"}",
            "system": 0,
        }))
        .unwrap();

        assert!(column.is_date_time());
        assert!(!column.is_system());
        assert_eq!(column.meta()["date_format"], "YYYY-MM-DD");

        let column: ColumnInfo = serde_json::from_value(serde_json::json!({
            "id": "c2",
            "title": "CreatedAt",
            "uidt": "CreatedTime",
            "meta": null,
            "system": true,
        }))
        .unwrap();

        assert!(column.is_system());
        assert!(column.meta().is_empty());
    }
}
