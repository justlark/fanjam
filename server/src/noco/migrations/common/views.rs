use std::fmt;

use serde::Deserialize;
use serde_json::json;
use worker::Method;

use crate::{log, noco::Client};

use super::{RefSetter, TableId, ViewId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewType {
    Form,
}

impl ViewType {
    fn endpoint(self) -> &'static str {
        match self {
            ViewType::Form => "forms",
        }
    }

    pub fn code(self) -> u32 {
        match self {
            ViewType::Form => 1,
        }
    }
}

pub struct ViewRequest<'a> {
    pub body: serde_json::Value,
    pub table_id: TableId,
    pub kind: ViewType,
    pub table_ref: RefSetter<'a, ViewId>,
}

impl fmt::Debug for ViewRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewRequest")
            .field("body", &self.body)
            .finish_non_exhaustive()
    }
}

pub async fn create_views(
    client: &Client,
    requests: Vec<ViewRequest<'_>>,
    env: log::EnvRef<'_>,
) -> anyhow::Result<()> {
    #[derive(Debug, Deserialize)]
    struct PostViewResponse {
        id: ViewId,
    }

    for request in requests {
        let view_id = client
            .build_request_v2(
                Method::Post,
                &format!(
                    "/meta/tables/{}/{}",
                    request.table_id,
                    request.kind.endpoint()
                ),
            )
            .with_json(&request.body)?
            .fetch::<PostViewResponse>()
            .await?
            .id;

        let view_name = request
            .body
            .as_object()
            .and_then(|obj| obj.get("title"))
            .and_then(|title| title.as_str())
            .unwrap_or("Unknown");

        log::log(log::Message {
            id: log::Id::NocoViewCreated,
            env: env.clone(),
            msg: &format!(
                "Created Noco view `{}` of type {:?} with ID `{}`",
                view_name, request.kind, view_id
            ),
        });

        (request.table_ref)(view_id.clone());
    }

    Ok(())
}

pub async fn lock_views(
    client: &Client,
    views: Vec<ViewId>,
    env: log::EnvRef<'_>,
) -> anyhow::Result<()> {
    for view_id in views {
        client
            .build_request_v2(Method::Patch, &format!("/meta/views/{view_id}"))
            .with_json(&json!({
                "lock_type": "locked",
            }))?
            .exec()
            .await?;

        log::log(log::Message {
            id: log::Id::NocoViewLocked,
            env: env.clone(),
            msg: &format!("Locked Noco view with ID `{}`", view_id),
        });
    }

    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct ViewInfo {
    pub id: ViewId,
    pub is_default: Option<bool>,
}

#[derive(Debug)]
pub struct ViewIds {
    views: Vec<ViewInfo>,
}

impl From<Vec<ViewInfo>> for ViewIds {
    fn from(views: Vec<ViewInfo>) -> Self {
        Self { views }
    }
}

impl ViewIds {
    pub fn find_default(&self) -> Option<ViewId> {
        self.views
            .iter()
            .find(|view| view.is_default == Some(true))
            .map(|view| view.id.clone())
    }
}

pub async fn list_views(client: &Client, table_id: &TableId) -> anyhow::Result<Vec<ViewInfo>> {
    #[derive(Debug, Deserialize)]
    struct GetViewsResponse {
        list: Vec<ViewInfo>,
    }

    Ok(client
        .build_request_v2(Method::Get, &format!("/meta/tables/{table_id}/views"))
        .fetch::<GetViewsResponse>()
        .await?
        .list)
}
