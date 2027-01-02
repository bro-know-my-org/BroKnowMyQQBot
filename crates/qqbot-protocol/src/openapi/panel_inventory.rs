use std::collections::HashSet;

use serde::{Deserialize, de::Error};

use super::{ApiError, OpenApiClient, validate_path_id};
use crate::panel::{
    PanelDetail, PanelListRequest, PanelPage, PanelRecord, PanelScope, PanelTargetType,
};

const MAX_PANELS: usize = 20;
const DETAIL_TARGET_LIMIT: usize = 1000;

pub(super) fn validate_panel_id(id: &str) -> Result<(), ApiError> {
    validate_path_id("panel_id", id)?;
    // URL path construction silently drops dot segments.
    if matches!(id, "." | "..") || id.chars().any(char::is_whitespace) {
        return Err(ApiError::InvalidRequest("invalid QQ panel ID".into()));
    }
    Ok(())
}

pub(super) fn inconsistent(reason: &'static str) -> ApiError {
    ApiError::Decode(serde_json::Error::custom(reason))
}

pub(super) fn with_scope(error: ApiError, operation: &'static str, scope: PanelScope) -> ApiError {
    match error {
        ApiError::Decode(source) => ApiError::PanelDecode {
            operation,
            scope,
            source,
        },
        other => other,
    }
}

pub(super) fn validate_page(page: PanelPage) -> Result<PanelPage, ApiError> {
    if page.is_end != page.next_cursor.is_empty()
        || (!page.is_end && (page.records.is_empty() || !valid_token(&page.next_cursor)))
    {
        return Err(inconsistent("invalid QQ panel pagination"));
    }
    Ok(page)
}

// The general-purpose PanelDetail defaults absent arrays to empty. Inventory
// needs positive evidence of an empty group set before it can authorize cleanup.
#[derive(Deserialize)]
struct InventoryDetail {
    #[serde(flatten)]
    record: PanelRecord,
    #[serde(default)]
    user_openids: Vec<String>,
    group_openids: Option<Vec<String>>,
}

impl InventoryDetail {
    fn checked(self, listed: &PanelRecord) -> Result<PanelDetail, ApiError> {
        // List and detail may omit timestamps independently.
        let record = &self.record;
        if record.panel_id != listed.panel_id
            || record.scope != listed.scope
            || record.target_type != listed.target_type
            || record.panel != listed.panel
            || record.version != listed.version
            || record
                .created_at
                .zip(listed.created_at)
                .is_some_and(|(a, b)| a != b)
            || record
                .updated_at
                .zip(listed.updated_at)
                .is_some_and(|(a, b)| a != b)
        {
            return Err(inconsistent("QQ panel list and detail disagree"));
        }
        let targeted = listed.target_type == PanelTargetType::Specific;
        if targeted && !matches!(listed.scope, PanelScope::Group | PanelScope::C2c) {
            return Err(inconsistent("unsupported QQ panel target scope"));
        }
        let groups = match (listed.scope, targeted, self.group_openids) {
            (PanelScope::Group, true, Some(ids)) if ids.len() < DETAIL_TARGET_LIMIT => ids,
            (PanelScope::Group, true, Some(_)) => {
                return Err(inconsistent("incomplete QQ panel group list"));
            }
            (PanelScope::Group, true, None) => {
                return Err(ApiError::Decode(serde_json::Error::missing_field(
                    "group_openids",
                )));
            }
            (_, _, Some(ids)) if !ids.is_empty() => {
                return Err(inconsistent("unexpected QQ panel groups"));
            }
            _ => Vec::new(),
        };
        if !(self.user_openids.is_empty() || targeted && listed.scope == PanelScope::C2c) {
            return Err(inconsistent("unexpected QQ panel users"));
        }
        for ids in [&groups, &self.user_openids] {
            let mut unique = HashSet::new();
            if ids.iter().any(|id| !valid_token(id) || !unique.insert(id)) {
                return Err(inconsistent("invalid or duplicate QQ panel target"));
            }
        }
        Ok(PanelDetail {
            record: self.record,
            user_openids: self.user_openids,
            group_openids: groups,
        })
    }
}

fn valid_token(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl OpenApiClient {
    /// Recheck a listed panel immediately before a write. The caller must
    /// compare the returned targets with the expected associations.
    pub async fn checked_panel(&self, listed: &PanelRecord) -> Result<PanelDetail, ApiError> {
        validate_panel_id(&listed.panel_id)?;
        let url = self.endpoint(&["v2", "panels", &listed.panel_id])?;
        self.get_inventory_json::<InventoryDetail>(url)
            .await
            .and_then(|detail| detail.checked(listed))
            .map_err(|error| with_scope(error, "detail", listed.scope))
    }

    /// Lists all four scopes and checks every detail against its list record.
    /// Returns no partial inventory on inconsistent pagination, duplicate IDs,
    /// or missing or potentially truncated group associations.
    pub async fn panel_inventory(&self) -> Result<Vec<PanelDetail>, ApiError> {
        let mut records = Vec::new();
        let mut ids = HashSet::new();
        for scope in [
            PanelScope::C2c,
            PanelScope::Group,
            PanelScope::Channel,
            PanelScope::Dm,
        ] {
            let mut request = PanelListRequest {
                scope,
                cursor: None,
                limit: Some(50),
            };
            let mut cursors = HashSet::new();
            loop {
                let page = self.panels(&request).await?;
                if !page.is_end && !cursors.insert(page.next_cursor.clone()) {
                    return Err(with_scope(
                        inconsistent("invalid QQ panel pagination"),
                        "list",
                        scope,
                    ));
                }
                for record in page.records {
                    if records.len() >= MAX_PANELS
                        || record.scope != scope
                        || validate_panel_id(&record.panel_id).is_err()
                        || !ids.insert(record.panel_id.clone())
                    {
                        return Err(with_scope(
                            inconsistent("invalid or duplicate QQ panel record"),
                            "list",
                            scope,
                        ));
                    }
                    records.push(record);
                }
                if page.is_end {
                    break;
                }
                request.cursor = Some(page.next_cursor);
            }
        }

        let mut details = Vec::with_capacity(records.len());
        for record in records {
            details.push(self.checked_panel(&record).await?);
        }
        Ok(details)
    }
}
