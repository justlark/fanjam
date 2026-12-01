use std::{collections::HashMap, fmt};

use serde::{Deserialize, Serialize};
use worker::Method;

use crate::{log, noco::Client};

use super::{BaseId, RefSetter, TableId};

#[derive(Debug, Serialize, Deserialize)]
pub struct TableInfo {
    pub id: TableId,
    #[serde(rename = "table_name")]
    pub name: String,
}

#[worker::send]
pub async fn list_tables(client: &Client, base_id: &BaseId) -> anyhow::Result<Vec<TableInfo>> {
    #[derive(Debug, Deserialize)]
    struct GetTablesResponse {
        list: Vec<TableInfo>,
    }

    Ok(client
        .build_request_v2(Method::Get, &format!("/meta/bases/{base_id}/tables"))
        .fetch::<GetTablesResponse>()
        .await?
        .list)
}

pub struct TableIds {
    pub events: TableId,
    pub locations: TableId,
    pub people: TableId,
    pub tags: TableId,
    pub about: TableId,
    pub links: TableId,
    // This table was removed in a migration.
    pub files: Option<TableId>,
    pub pages: TableId,
    pub announcements: TableId,
    // These tables were added in migration n09. They're optional so that environments which haven't
    // applied that migration yet keep working; they just have no vendors.
    pub vendors: Option<TableId>,
    pub vendor_pages: Option<TableId>,
    // These tables were added in migration n10.
    pub passwords: Option<TableId>,
}

impl TryFrom<Vec<TableInfo>> for TableIds {
    type Error = anyhow::Error;

    fn try_from(tables: Vec<TableInfo>) -> Result<Self, Self::Error> {
        let mut ids = HashMap::new();
        for table in tables {
            ids.insert(table.name, table.id);
        }

        Ok(TableIds {
            events: ids
                .remove("events")
                .ok_or_else(|| anyhow::anyhow!("Missing 'events' table in cache"))?,
            locations: ids
                .remove("locations")
                .ok_or_else(|| anyhow::anyhow!("Missing 'locations' table in cache"))?,
            people: ids
                .remove("people")
                .ok_or_else(|| anyhow::anyhow!("Missing 'people' table in cache"))?,
            tags: ids
                .remove("tags")
                .ok_or_else(|| anyhow::anyhow!("Missing 'tags' table in cache"))?,
            about: ids
                .remove("about")
                .ok_or_else(|| anyhow::anyhow!("Missing 'about' table in cache"))?,
            links: ids
                .remove("links")
                .ok_or_else(|| anyhow::anyhow!("Missing 'links' table in cache"))?,
            files: ids.remove("files"),
            pages: ids
                .remove("pages")
                .ok_or_else(|| anyhow::anyhow!("Missing 'pages' table in cache"))?,
            announcements: ids
                .remove("announcements")
                .ok_or_else(|| anyhow::anyhow!("Missing 'announcements' table in cache"))?,
            vendors: ids.remove("vendors"),
            vendor_pages: ids.remove("vendor_pages"),
            passwords: ids.remove("passwords"),
        })
    }
}

pub struct TableRequest<'a> {
    pub body: serde_json::Value,
    pub table_ref: RefSetter<'a, TableId>,
}

impl fmt::Debug for TableRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableRequest")
            .field("body", &self.body)
            .finish_non_exhaustive()
    }
}

pub async fn create_tables(
    client: &Client,
    base_id: &BaseId,
    requests: Vec<TableRequest<'_>>,
    env: log::EnvRef<'_>,
) -> anyhow::Result<()> {
    #[derive(Debug, Deserialize)]
    struct PostTableResponse {
        id: TableId,
    }

    for request in requests {
        let table_id = client
            .build_request_v2(Method::Post, &format!("/meta/bases/{base_id}/tables"))
            .with_json(&request.body)?
            .fetch::<PostTableResponse>()
            .await?
            .id;

        let table_name = request
            .body
            .as_object()
            .and_then(|obj| obj.get("title"))
            .and_then(|title| title.as_str())
            .unwrap_or("Unknown");

        log::log(log::Message {
            id: log::Id::NocoTableCreated,
            env: env.clone(),
            msg: &format!("Created Noco table `{}` with ID `{}`", table_name, table_id),
        });

        (request.table_ref)(table_id.clone());
    }

    Ok(())
}

pub async fn delete_tables(
    client: &Client,
    table_ids: &[&TableId],
    env: log::EnvRef<'_>,
) -> anyhow::Result<()> {
    for table_id in table_ids {
        client
            .build_request_v2(Method::Delete, &format!("/meta/tables/{table_id}"))
            .exec()
            .await?;

        log::log(log::Message {
            id: log::Id::NocoTableDeleted,
            env: env.clone(),
            msg: &format!("Deleted Noco table with ID `{}`", table_id),
        });
    }

    Ok(())
}
