use super::{
    Desired,
    journal::Journal,
    plan::{Change, Inventory, Owned, Step, plan_moves},
};
use qqbot_protocol::{
    ApiError, OpenApiClient,
    panel::{
        CreatePanelRequest, Panel, PanelDetail, PanelScope, PanelTargetOperation, PanelTargetType,
        UpdatePanelRequest, UpdatePanelTargetsRequest,
    },
};
use tokio::sync::watch;
use tracing::warn;

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("panel journal unavailable")]
    Store(#[from] rusqlite::Error),
    #[error("invalid panel journal")]
    Json(#[from] serde_json::Error),
    #[error("panel ownership or group conflict")]
    Conflict,
    #[error("panel capacity insufficient: need {0} additional slots, {1} available")]
    Capacity(usize, usize),
    #[error("unknown result; manual verification required")]
    Unknown,
    #[error("partially applied; missing or remaining targets: {0}")]
    Partial(usize),
    #[error("empty creation removed; check target bindings")]
    EmptyCreate,
    #[error("catalog changed")]
    Stale,
    #[error("QQ panel API unavailable or request rejected")]
    Api(#[from] ApiError),
    #[error("QQ panel inventory unavailable")]
    Read(ApiError),
    #[error("QQ panel publication requires a persistent database")]
    Volatile,
}

type Result<T> = std::result::Result<T, Failure>;

fn observed(remote: &[PanelDetail], marker: &str) -> Result<Option<Owned>> {
    let mut matched = remote
        .iter()
        .filter(|d| d.record.panel.remark.as_deref() == Some(marker));
    let Some(d) = matched.next() else {
        return Ok(None);
    };
    if matched.next().is_some()
        || d.record.scope != PanelScope::Group
        || d.record.target_type != PanelTargetType::Specific
        || !d.user_openids.is_empty()
        || d.group_openids.len() >= 1000
    {
        return Err(Failure::Conflict);
    }
    Ok(Some(Owned {
        id: d.record.panel_id.clone(),
        items: d.record.panel.items.clone().ok_or(Failure::Conflict)?,
        groups: d.group_openids.iter().cloned().collect(),
    }))
}

fn check(remote: &[PanelDetail], owned: &Inventory, desired: &Desired) -> Result<()> {
    for (marker, panel) in owned {
        if observed(remote, marker)?.as_ref() != Some(panel) {
            return Err(Failure::Conflict);
        }
    }
    for d in remote {
        if d.record.scope == PanelScope::Group
            && !owned.values().any(|p| p.id == d.record.panel_id)
            && (d.record.target_type == PanelTargetType::All
                || d.group_openids.iter().any(|g| {
                    desired.contains_key(g) || owned.values().any(|p| p.groups.contains(g))
                }))
        {
            return Err(Failure::Conflict);
        }
    }
    Ok(())
}

// Only differences inside the recorded batch are attributable to this writer.
fn recover(
    journal: &mut Journal,
    remote: &[PanelDetail],
    owned: &mut Inventory,
    step: &Step,
    completed: bool,
) -> Result<()> {
    let marker = &step.marker;
    let actual = observed(remote, marker)?;
    let before = owned.get(marker);
    if let Some(expected) = journal.expected_id()? {
        if actual.as_ref().is_none_or(|p| p.id != expected) {
            return Err(Failure::Conflict);
        }
    }
    // An unchanged before-image is also possible while a timed-out request
    // is still in flight. Never forget its intent or submit it a second time.
    if before.is_some() && before == actual.as_ref() {
        return Err(Failure::Unknown);
    }
    let missing = match (&step.change, before, &actual) {
        (Change::Create(items, groups), None, Some(p))
            if p.items == *items && p.groups.is_subset(groups) =>
        {
            groups.len() - p.groups.len()
        }
        (Change::Create(..), None, None) => return Err(Failure::Unknown),
        (Change::Delete, Some(old), None)
            if !remote.iter().any(|d| d.record.panel_id == old.id) =>
        {
            0
        }
        (Change::Replace(items), Some(old), Some(p))
            if old.id == p.id && old.groups == p.groups && &p.items == items =>
        {
            0
        }
        (Change::Add(groups), Some(old), Some(p))
            if old.id == p.id
                && old.items == p.items
                && old.groups.is_subset(&p.groups)
                && (&p.groups - &old.groups).is_subset(groups) =>
        {
            groups.difference(&p.groups).count()
        }
        (Change::Remove(groups) | Change::Migrate(groups), Some(old), Some(p))
            if old.id == p.id
                && old.items == p.items
                && p.groups.is_subset(&old.groups)
                && (&old.groups - &p.groups).is_subset(groups) =>
        {
            groups.intersection(&p.groups).count()
        }
        _ => return Err(Failure::Conflict),
    };
    if missing > 0 && !completed {
        return Err(Failure::Unknown);
    }
    let orphan = matches!(step.change, Change::Create(..))
        && actual.as_ref().is_some_and(|p| p.groups.is_empty());
    journal.confirm(
        marker,
        actual.as_ref(),
        orphan,
        matches!(step.change, Change::Migrate(_)),
    )?;
    if let Some(p) = actual {
        owned.insert(marker.clone(), p);
    } else {
        owned.remove(marker);
    }
    if missing > 0 {
        return Err(Failure::Partial(missing));
    }
    Ok(())
}

async fn send(api: &OpenApiClient, step: &Step, owned: &Inventory) -> Result<Option<String>> {
    let panel = |items| Panel {
        items: Some(items),
        remark: Some(step.marker.clone()),
        version: None,
    };
    let id = || {
        owned
            .get(&step.marker)
            .map(|p| p.id.as_str())
            .ok_or(Failure::Conflict)
    };
    match &step.change {
        Change::Create(items, groups) => {
            let created = api
                .create_panel(&CreatePanelRequest {
                    scope: PanelScope::Group,
                    target_type: PanelTargetType::Specific,
                    group_openids: Some(groups.iter().cloned().collect()),
                    user_openids: None,
                    panel: panel(items.clone()),
                })
                .await?;
            return Ok(Some(created.panel_id));
        }
        Change::Replace(items) => {
            api.update_panel(
                id()?,
                &UpdatePanelRequest {
                    panel: panel(items.clone()),
                },
            )
            .await?;
        }
        Change::Delete => api.delete_panel(id()?).await?,
        Change::Add(groups) | Change::Remove(groups) | Change::Migrate(groups) => {
            let op = if matches!(step.change, Change::Add(_)) {
                PanelTargetOperation::Add
            } else {
                PanelTargetOperation::Del
            };
            api.update_panel_targets(
                id()?,
                &UpdatePanelTargetsRequest {
                    op,
                    user_openids: None,
                    group_openids: Some(groups.iter().cloned().collect()),
                },
            )
            .await?;
        }
    }
    Ok(None)
}

fn current(generation: &watch::Receiver<u64>) -> Result<()> {
    if matches!(generation.has_changed(), Ok(false)) {
        Ok(())
    } else {
        Err(Failure::Stale)
    }
}

async fn verify_before_write(
    api: &OpenApiClient,
    remote: &[PanelDetail],
    owned: &Inventory,
    step: &Step,
) -> Result<()> {
    if let Some(panel) = owned.get(&step.marker) {
        let listed = remote
            .iter()
            .find(|d| d.record.panel_id == panel.id)
            .ok_or(Failure::Conflict)?;
        let fresh = api
            .checked_panel(&listed.record)
            .await
            .map_err(Failure::Read)?;
        if observed(&[fresh], &step.marker)?.as_ref() != Some(panel) {
            return Err(Failure::Conflict);
        }
    }
    Ok(())
}

fn not_dispatched(error: &ApiError) -> bool {
    match error {
        ApiError::Authentication(_)
        | ApiError::InvalidPanelRequest(_)
        | ApiError::InvalidRequest(_)
        | ApiError::InvalidUrl(_) => true,
        ApiError::Request(e) => e.is_connect() || e.is_builder(),
        ApiError::HttpStatus { status, .. } => matches!(
            *status,
            reqwest::StatusCode::UNAUTHORIZED
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::TOO_MANY_REQUESTS
        ),
        _ => false,
    }
}

async fn dispatch(
    api: &OpenApiClient,
    stop_signal: Option<bot_core::ShutdownSignal>,
    step: &Step,
    owned: &Inventory,
    generation: &watch::Receiver<u64>,
) -> Result<Option<String>> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let authorized = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&authorized);
    let guard = generation.clone();
    let shutdown = stop_signal.clone();
    let writer = api.clone().with_write_guard(move || {
        let allowed = current(&guard).is_ok()
            && !shutdown
                .as_ref()
                .is_some_and(bot_core::ShutdownSignal::is_shutdown);
        flag.store(allowed, Ordering::Release);
        allowed
    });
    let request = send(&writer, step, owned);
    tokio::pin!(request);
    if let Some(mut stop) = stop_signal {
        tokio::select! {
            result = &mut request => return result,
            () = stop.cancelled() => {
                // This task alone polls the request. Before authorization we can
                // abandon token refresh without losing an in-flight write.
                if !authorized.load(Ordering::Acquire) {
                    return Err(ApiError::InvalidRequest("write cancelled before dispatch".into()).into());
                }
            }
        }
    }
    request.await
}

async fn apply(
    api: &OpenApiClient,
    journal: &mut Journal,
    owned: &mut Inventory,
    step: &Step,
    generation: &watch::Receiver<u64>,
    remote: &[PanelDetail],
) -> Result<Vec<PanelDetail>> {
    current(generation)?;
    verify_before_write(api, remote, owned, step).await?;
    let shutdown = journal.stop.clone();
    if shutdown
        .as_ref()
        .is_some_and(bot_core::ShutdownSignal::is_shutdown)
    {
        return Err(Failure::Stale);
    }
    current(generation)?;
    journal.begin(step)?;
    if let Err(error) = current(generation) {
        journal.cancel_unsent().await?;
        return Err(error);
    }
    let result = dispatch(api, shutdown, step, owned, generation).await;
    match result {
        Ok(ref id) => journal.record_response(id.as_deref()).await?,
        Err(Failure::Api(e)) if not_dispatched(&e) => {
            journal.cancel_unsent().await?;
            if e.retry_after().is_none() {
                current(generation)?;
            }
            return Err(e.into());
        }
        Err(Failure::Api(ref e)) => {
            if matches!(
                e,
                ApiError::Platform { .. }
                    | ApiError::HttpStatus {
                        status: reqwest::StatusCode::BAD_REQUEST,
                        ..
                    }
            ) {
                journal.record_response(None).await?;
            }
            if let ApiError::Decode(source) = e {
                let operation = match step.change {
                    Change::Create(..) => "create",
                    Change::Replace(_) => "update",
                    Change::Add(_) => "target.add",
                    Change::Remove(_) | Change::Migrate(_) => "target.del",
                    Change::Delete => "delete",
                };
                report_decode(source, Some(operation), Some(PanelScope::Group));
            } else {
                report(e);
            }
            if let Some(delay) = e.retry_after() {
                tokio::time::sleep(delay).await;
            }
        }
        _ => {}
    }
    let remote = api.panel_inventory().await.map_err(Failure::Read)?;
    let completed = journal.has_response()?;
    recover(journal, &remote, owned, step, completed)?;
    Ok(remote)
}

pub(super) fn report(e: &ApiError) {
    match e {
        ApiError::HttpStatus { status, code, .. } => {
            warn!(status = status.as_u16(), ?code, "QQ panel request rejected");
        }
        ApiError::Platform { code, .. } => warn!(code, "QQ panel request rejected"),
        ApiError::PanelDecode {
            operation,
            scope,
            source,
        } => report_decode(source, Some(operation), Some(*scope)),
        ApiError::Decode(source) => report_decode(source, None, None),
        _ => warn!("QQ panel request failed; result unverified"),
    }
}

fn report_decode(error: &serde_json::Error, operation: Option<&str>, scope: Option<PanelScope>) {
    // A Serde error can quote remote data. Only log known schema field names.
    let message = error.to_string();
    let missing_field = message
        .strip_prefix("missing field `")
        .and_then(|message| message.split_once('`'))
        .and_then(|(field, _)| match field {
            "desc" | "group_openids" | "is_end" | "name" | "next_cursor" | "only_admin"
            | "panel" | "panel_id" | "records" | "scope" | "target_type" | "type" | "version" => {
                Some(field)
            }
            _ => None,
        });
    warn!(
        operation,
        scope = scope.map(PanelScope::as_str),
        missing_field,
        category = ?error.classify(),
        line = error.line(),
        column = error.column(),
        "QQ panel response could not be decoded"
    );
}

pub(super) async fn reconcile(
    api: &OpenApiClient,
    journal: &mut Journal,
    desired: &Desired,
    generation: &watch::Receiver<u64>,
) -> Result<()> {
    let mut owned = journal.load()?;
    let pending = journal.pending()?;
    if desired.is_empty() && owned.is_empty() && pending.is_none() {
        return journal.settled();
    }
    let mut remote = api.panel_inventory().await.map_err(Failure::Read)?;
    if let Some(step) = pending {
        let completed = journal.has_response()?;
        match recover(journal, &remote, &mut owned, &step, completed) {
            Err(Failure::Partial(n)) => warn!(n, "QQ panel recovery found an incomplete batch"),
            result => result?,
        }
    }
    check(&remote, &owned, desired)?;
    let mut filtered;
    let mut desired = desired;
    let mut suppressed = false;
    if let Some(Step {
        marker,
        change: Change::Create(items, targets),
    }) = journal.cleanup()?
    {
        if !owned.get(&marker).is_some_and(|p| p.groups.is_empty()) {
            return Err(Failure::Conflict);
        }
        let cleanup = Step {
            marker,
            change: Change::Delete,
        };
        remote = apply(api, journal, &mut owned, &cleanup, generation, &remote).await?;
        check(&remote, &owned, desired)?;
        // A failed migration still reserves its source. Never treat an
        // unattached target as revoked merely to suppress another create.
        let moves = journal.moves()?;
        if targets
            .iter()
            .any(|g| desired.get(g) == Some(&items) && moves.values().any(|set| set.contains(g)))
        {
            return Err(Failure::EmptyCreate);
        }
        filtered = desired.clone();
        for target in targets {
            if filtered.get(&target) == Some(&items) {
                filtered.remove(&target);
                suppressed = true;
            }
        }
        desired = &filtered;
    }
    let steps = plan_moves(&owned, desired, remote.len(), &journal.moves()?)
        .map_err(|(a, b)| Failure::Capacity(a, b))?;
    let mut expected_total = remote.len();
    for step in steps {
        // An operator may have consumed a reserved slot since the initial plan.
        if remote.len() > expected_total {
            return Err(Failure::Conflict);
        }
        let operation = match &step.change {
            Change::Create(..) => {
                expected_total += 1;
                "create"
            }
            Change::Delete => {
                expected_total -= 1;
                "delete"
            }
            Change::Replace(_) => "replace",
            Change::Add(_) => "add",
            Change::Remove(_) | Change::Migrate(_) => "remove",
        };
        tracing::debug!(operation, "QQ panel batch pending");
        let result = apply(api, journal, &mut owned, &step, generation, &remote).await;
        if result.is_err() {
            warn!(operation, "QQ panel batch did not complete");
        }
        if result.is_err()
            && matches!(step.change, Change::Create(..))
            && owned.get(&step.marker).is_some_and(|p| p.groups.is_empty())
        {
            let empty = api.panel_inventory().await.map_err(Failure::Read)?;
            check(&empty, &owned, desired)?;
            let cleanup = Step {
                marker: step.marker,
                change: Change::Delete,
            };
            apply(api, journal, &mut owned, &cleanup, generation, &empty).await?;
            if matches!(result, Err(Failure::Partial(_))) {
                return Err(Failure::EmptyCreate);
            }
        }
        remote = result?;
        check(&remote, &owned, desired)?;
    }
    journal.settled()?;
    if suppressed {
        return Err(Failure::EmptyCreate);
    }
    Ok(())
}
