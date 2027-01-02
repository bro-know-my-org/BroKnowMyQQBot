use std::{collections::HashMap, sync::Arc};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post, put},
};
use qqbot_protocol::{
    ApiError, CreatePanelRequest, OpenApiClient, Panel, PanelItem, PanelItemType, PanelListRequest,
    PanelScope, PanelTargetOperation, PanelTargetType, PanelValidationError, TokenManager,
    UpdatePanelRequest, UpdatePanelTargetsRequest,
};
use reqwest::Client;
use secrecy::SecretString;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};
use url::Url;

#[derive(Default)]
struct Observations {
    token_calls: AtomicUsize,
    requests: Mutex<Vec<(String, Value)>>,
}

async fn token(State(observations): State<Arc<Observations>>) -> Json<Value> {
    observations.token_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({"access_token":"token","expires_in":7200}))
}

async fn list_panels(
    State(observations): State<Arc<Observations>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    observations
        .requests
        .lock()
        .await
        .push(("list".to_owned(), json!(query)));
    Json(json!({
        "records":[{
            "panel_id":"panel-list",
            "scope":"c2c",
            "target_type":"all",
            "panel":{"items":[],"remark":"listed"},
            "version":2
        }],
        "next_cursor":"next",
        "is_end":false
    }))
}

async fn create_panel(
    State(observations): State<Arc<Observations>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    observations
        .requests
        .lock()
        .await
        .push(("create".to_owned(), body));
    Json(json!({"panel_id":"panel-created"}))
}

async fn get_panel(Path(panel_id): Path<String>) -> Json<Value> {
    Json(json!({
        "panel_id":panel_id,
        "scope":"group",
        "target_type":"specific",
        "panel":{"items":[],"remark":"detail","version":6},
        "created_at":"2026-08-12T10:00:00+08:00",
        "updated_at":"2026-08-13T11:30:00+08:00",
        "version":7,
        "user_openids":[],
        "group_openids":["group-1"]
    }))
}

async fn update_panel(
    State(observations): State<Arc<Observations>>,
    Path(panel_id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    observations
        .requests
        .lock()
        .await
        .push((format!("update:{panel_id}"), body));
    Json(json!({"version":8}))
}

async fn delete_panel(
    State(observations): State<Arc<Observations>>,
    Path(panel_id): Path<String>,
) -> StatusCode {
    observations
        .requests
        .lock()
        .await
        .push((format!("delete:{panel_id}"), json!(null)));
    StatusCode::NO_CONTENT
}

async fn update_targets(
    State(observations): State<Arc<Observations>>,
    Path(panel_id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    observations
        .requests
        .lock()
        .await
        .push((format!("target:{panel_id}"), body));
    if panel_id == "panel-empty" {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Json(json!({})).into_response()
    }
}

async fn client() -> (OpenApiClient, JoinHandle<()>, Arc<Observations>) {
    let observations = Arc::new(Observations::default());
    let app = Router::new()
        .route("/app/getAppAccessToken", post(token))
        .route("/v2/panels", get(list_panels).post(create_panel))
        .route(
            "/v2/panels/{panel_id}",
            get(get_panel).put(update_panel).delete(delete_panel),
        )
        .route("/v2/panels/{panel_id}/target", put(update_targets))
        .with_state(Arc::clone(&observations));
    let (client, task) = serve(app).await;
    (client, task, observations)
}

async fn serve(app: Router) -> (OpenApiClient, JoinHandle<()>) {
    serve_with_api_url(app, None).await
}

async fn serve_with_api_url(app: Router, api_url: Option<Url>) -> (OpenApiClient, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base_url = Url::parse(&format!("http://{address}/")).unwrap();
    let tokens = TokenManager::with_client_and_endpoint(
        Client::new(),
        base_url.join("app/getAppAccessToken").unwrap(),
        "app-id",
        SecretString::from("secret".to_owned().into_boxed_str()),
    );
    (
        OpenApiClient::with_base_url(api_url.unwrap_or(base_url), tokens).unwrap(),
        server_task,
    )
}

fn panel() -> Panel {
    Panel {
        items: Some(vec![
            PanelItem {
                name: "帮助".to_owned(),
                desc: "查看帮助".to_owned(),
                item_type: PanelItemType::Command,
                only_admin: false,
                link: None,
            },
            PanelItem {
                name: "官网".to_owned(),
                desc: "打开官网".to_owned(),
                item_type: PanelItemType::Link,
                only_admin: true,
                link: Some("https://example.com".to_owned()),
            },
        ]),
        remark: Some("panel remark".to_owned()),
        version: None,
    }
}

async fn assert_invalid_create_targets_before_authentication(client: &OpenApiClient) {
    for scope in [PanelScope::C2c, PanelScope::Group] {
        let field = if scope == PanelScope::C2c {
            "user_openids"
        } else {
            "group_openids"
        };
        for (openids, expected) in [
            (Vec::new(), PanelValidationError::MissingTargetObjects),
            (
                (0..21).map(|index| format!("openid-{index}")).collect(),
                PanelValidationError::TooManyTargets {
                    field,
                    count: 21,
                    maximum: 20,
                },
            ),
            (
                vec![String::new()],
                PanelValidationError::EmptyOpenId { field, index: 0 },
            ),
            (
                vec!["bad id".to_owned()],
                PanelValidationError::InvalidOpenId { field, index: 0 },
            ),
        ] {
            let request = CreatePanelRequest {
                scope,
                target_type: PanelTargetType::Specific,
                user_openids: (scope == PanelScope::C2c).then_some(openids.clone()),
                group_openids: (scope == PanelScope::Group).then_some(openids),
                panel: panel(),
            };
            match client.create_panel(&request).await.unwrap_err() {
                ApiError::InvalidPanelRequest(actual) => assert_eq!(actual, expected),
                other => panic!("expected invalid panel request, got {other}"),
            }
        }
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "all typed panel endpoint response contracts are easier to verify in one flow"
)]
async fn executes_all_panel_endpoints_with_typed_responses() {
    let (client, server_task, observations) = client().await;

    let page = client
        .panels(&PanelListRequest {
            scope: PanelScope::C2c,
            cursor: Some(String::new()),
            limit: Some(50),
        })
        .await
        .unwrap();
    assert_eq!(page.records[0].panel_id, "panel-list");
    assert!(page.records[0].created_at.is_none());
    assert_eq!(page.records[0].version, 2);
    assert_eq!(page.next_cursor, "next");
    assert!(!page.is_end);

    let created = client
        .create_panel(&CreatePanelRequest {
            scope: PanelScope::Group,
            target_type: PanelTargetType::Specific,
            user_openids: None,
            group_openids: Some(vec!["group-1".to_owned()]),
            panel: panel(),
        })
        .await
        .unwrap();
    assert_eq!(created.panel_id, "panel-created");

    let detail = client.panel("panel/id").await.unwrap();
    assert_eq!(detail.record.panel_id, "panel/id");
    assert_eq!(detail.record.panel.version, Some(6));
    assert_eq!(detail.record.version, 7);
    assert_eq!(detail.group_openids, ["group-1"]);
    assert_eq!(detail.user_openids, Vec::<String>::new());
    assert_eq!(
        detail.record.created_at.unwrap().to_rfc3339(),
        "2026-08-12T10:00:00+08:00"
    );
    assert_eq!(
        detail.record.updated_at.unwrap().to_rfc3339(),
        "2026-08-13T11:30:00+08:00"
    );

    let version = client
        .update_panel("panel/id", &UpdatePanelRequest { panel: panel() })
        .await
        .unwrap();
    assert_eq!(version.version, 8);
    client
        .update_panel_targets(
            "panel/id",
            &UpdatePanelTargetsRequest {
                op: PanelTargetOperation::Add,
                user_openids: None,
                group_openids: Some(vec!["group-1".to_owned()]),
            },
        )
        .await
        .unwrap();
    client
        .update_panel_targets(
            "panel-empty",
            &UpdatePanelTargetsRequest {
                op: PanelTargetOperation::Del,
                user_openids: Some(vec!["user-1".to_owned()]),
                group_openids: None,
            },
        )
        .await
        .unwrap();
    client.delete_panel("panel/id").await.unwrap();

    assert_eq!(observations.token_calls.load(Ordering::SeqCst), 1);
    let requests = observations.requests.lock().await;
    assert_eq!(requests[0].1["scope"], "c2c");
    assert_eq!(requests[0].1["cursor"], "");
    assert_eq!(requests[0].1["limit"], "50");
    assert_eq!(
        requests[1].1,
        json!({
            "scope":"group",
            "target_type":"specific",
            "group_openids":["group-1"],
            "panel":{
                "items":[
                    {"name":"帮助","desc":"查看帮助","type":"command","only_admin":false},
                    {"name":"官网","desc":"打开官网","type":"link","only_admin":true,
                     "link":"https://example.com"}
                ],
                "remark":"panel remark"
            }
        })
    );
    assert_eq!(requests[2].0, "update:panel/id");
    assert_eq!(requests[2].1, json!({"panel":requests[1].1["panel"]}));
    assert_eq!(requests[3].0, "target:panel/id");
    assert_eq!(
        requests[3].1,
        json!({"op":"add","group_openids":["group-1"]})
    );
    assert_eq!(requests[4].0, "target:panel-empty");
    assert_eq!(requests[4].1, json!({"op":"del","user_openids":["user-1"]}));
    assert_eq!(requests[5].0, "delete:panel/id");
    drop(requests);

    server_task.abort();
    assert!(server_task.await.is_err_and(|error| error.is_cancelled()));
}

#[tokio::test]
async fn rejects_invalid_panel_requests_before_authentication() {
    let (client, server_task, observations) = client().await;

    assert!(matches!(
        client
            .panels(&PanelListRequest {
                scope: PanelScope::C2c,
                cursor: None,
                limit: Some(0),
            })
            .await,
        Err(ApiError::InvalidPanelRequest(
            PanelValidationError::PageLimitOutOfRange { limit: 0 }
        ))
    ));

    let mut invalid_create = CreatePanelRequest {
        scope: PanelScope::Channel,
        target_type: PanelTargetType::Specific,
        user_openids: None,
        group_openids: None,
        panel: panel(),
    };
    assert!(matches!(
        client.create_panel(&invalid_create).await,
        Err(ApiError::InvalidPanelRequest(
            PanelValidationError::SpecificScopeUnsupported { .. }
        ))
    ));
    invalid_create.scope = PanelScope::Group;
    invalid_create.target_type = PanelTargetType::All;
    invalid_create.group_openids = Some(vec!["group-1".to_owned()]);
    assert!(matches!(
        client.create_panel(&invalid_create).await,
        Err(ApiError::InvalidPanelRequest(
            PanelValidationError::UnexpectedTargetField { .. }
        ))
    ));

    assert_invalid_create_targets_before_authentication(&client).await;

    let mut invalid_panel = panel();
    invalid_panel.items.as_mut().unwrap()[1].link = Some("http://example.com".to_owned());
    assert!(matches!(
        client
            .update_panel(
                "panel-1",
                &UpdatePanelRequest {
                    panel: invalid_panel
                }
            )
            .await,
        Err(ApiError::InvalidPanelRequest(
            PanelValidationError::InvalidItem { index: 1, source }
        )) if *source == PanelValidationError::InvalidHttpsUrl
    ));

    assert!(matches!(
        client
            .update_panel_targets(
                "panel-1",
                &UpdatePanelTargetsRequest {
                    op: PanelTargetOperation::Del,
                    user_openids: Some(vec!["user-1".to_owned()]),
                    group_openids: Some(vec!["group-1".to_owned()]),
                }
            )
            .await,
        Err(ApiError::InvalidPanelRequest(
            PanelValidationError::MultipleTargetKinds
        ))
    ));

    for result in [
        client.panel(" ").await.map(|_| ()),
        client
            .update_panel("", &UpdatePanelRequest { panel: panel() })
            .await
            .map(|_| ()),
        client.delete_panel(" ").await,
        client.delete_panel("..").await,
        client
            .update_panel_targets(
                "",
                &UpdatePanelTargetsRequest {
                    op: PanelTargetOperation::Add,
                    user_openids: Some(vec!["user-1".to_owned()]),
                    group_openids: None,
                },
            )
            .await,
    ] {
        assert!(matches!(result, Err(ApiError::InvalidRequest(_))));
    }

    assert_eq!(observations.token_calls.load(Ordering::SeqCst), 0);
    assert!(observations.requests.lock().await.is_empty());
    server_task.abort();
    assert!(server_task.await.is_err_and(|error| error.is_cancelled()));
}

#[test]
fn serializes_every_panel_enum_variant() {
    for (scope, wire) in [
        (PanelScope::C2c, "c2c"),
        (PanelScope::Group, "group"),
        (PanelScope::Channel, "channel"),
        (PanelScope::Dm, "dm"),
    ] {
        assert_eq!(scope.as_str(), wire);
        assert_eq!(serde_json::to_value(scope).unwrap(), wire);
    }

    for (target_type, wire) in [
        (PanelTargetType::All, "all"),
        (PanelTargetType::Specific, "specific"),
    ] {
        assert_eq!(serde_json::to_value(target_type).unwrap(), wire);
    }

    for (item_type, wire) in [
        (PanelItemType::Command, "command"),
        (PanelItemType::Link, "link"),
    ] {
        assert_eq!(serde_json::to_value(item_type).unwrap(), wire);
    }

    for (operation, wire) in [
        (PanelTargetOperation::Add, "add"),
        (PanelTargetOperation::Del, "del"),
    ] {
        assert_eq!(serde_json::to_value(operation).unwrap(), wire);
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "panel limits are clearer as one table-like boundary contract"
)]
fn validates_panel_boundaries_and_conditional_fields() {
    let command = PanelItem {
        name: "123456789012中".to_owned(),
        desc: format!("{}中", "a".repeat(28)),
        item_type: PanelItemType::Command,
        only_admin: false,
        link: None,
    };
    for scope in [PanelScope::C2c, PanelScope::Group] {
        let request = CreatePanelRequest {
            scope,
            target_type: PanelTargetType::Specific,
            user_openids: None,
            group_openids: None,
            panel: panel(),
        };
        assert!(request.validate().is_ok());
        let wire = serde_json::to_value(&request).unwrap();
        assert!(!wire.as_object().unwrap().contains_key("user_openids"));
        assert!(!wire.as_object().unwrap().contains_key("group_openids"));
    }

    for scope in [
        PanelScope::C2c,
        PanelScope::Group,
        PanelScope::Channel,
        PanelScope::Dm,
    ] {
        assert!(
            CreatePanelRequest {
                scope,
                target_type: PanelTargetType::All,
                user_openids: None,
                group_openids: None,
                panel: panel(),
            }
            .validate()
            .is_ok()
        );
        for (user_openids, group_openids) in [
            (Some(vec!["user-1".to_owned()]), None),
            (None, Some(vec!["group-1".to_owned()])),
            (
                Some(vec!["user-1".to_owned()]),
                Some(vec!["group-1".to_owned()]),
            ),
        ] {
            assert!(matches!(
                CreatePanelRequest {
                    scope,
                    target_type: PanelTargetType::All,
                    user_openids,
                    group_openids,
                    panel: panel(),
                }
                .validate(),
                Err(PanelValidationError::UnexpectedTargetField { .. })
            ));
        }
    }

    for (scope, legal_user, legal_group) in [
        (PanelScope::C2c, true, false),
        (PanelScope::Group, false, true),
    ] {
        for (has_user, has_group) in [(false, false), (true, false), (false, true), (true, true)] {
            let result = CreatePanelRequest {
                scope,
                target_type: PanelTargetType::Specific,
                user_openids: has_user.then(|| vec!["user-1".to_owned()]),
                group_openids: has_group.then(|| vec!["group-1".to_owned()]),
                panel: panel(),
            }
            .validate();
            if (!has_user || legal_user) && (!has_group || legal_group) {
                assert!(result.is_ok());
            } else {
                assert!(matches!(
                    result,
                    Err(PanelValidationError::UnexpectedTargetField { .. })
                ));
            }
        }
    }

    for scope in [PanelScope::Channel, PanelScope::Dm] {
        for (has_user, has_group) in [(false, false), (true, false), (false, true), (true, true)] {
            assert!(matches!(
                CreatePanelRequest {
                    scope,
                    target_type: PanelTargetType::Specific,
                    user_openids: has_user.then(|| vec!["user-1".to_owned()]),
                    group_openids: has_group.then(|| vec!["group-1".to_owned()]),
                    panel: panel(),
                }
                .validate(),
                Err(PanelValidationError::SpecificScopeUnsupported { .. })
            ));
        }
    }

    for scope in [PanelScope::C2c, PanelScope::Group] {
        let request_with = |openids: Vec<String>| CreatePanelRequest {
            scope,
            target_type: PanelTargetType::Specific,
            user_openids: (scope == PanelScope::C2c).then_some(openids.clone()),
            group_openids: (scope == PanelScope::Group).then_some(openids),
            panel: panel(),
        };
        assert!(
            request_with((0..20).map(|index| format!("openid-{index}")).collect())
                .validate()
                .is_ok()
        );
        for (openids, expected) in [
            (Vec::new(), PanelValidationError::MissingTargetObjects),
            (
                (0..21).map(|index| format!("openid-{index}")).collect(),
                PanelValidationError::TooManyTargets {
                    field: if scope == PanelScope::C2c {
                        "user_openids"
                    } else {
                        "group_openids"
                    },
                    count: 21,
                    maximum: 20,
                },
            ),
            (
                vec![String::new()],
                PanelValidationError::EmptyOpenId {
                    field: if scope == PanelScope::C2c {
                        "user_openids"
                    } else {
                        "group_openids"
                    },
                    index: 0,
                },
            ),
            (
                vec!["bad id".to_owned()],
                PanelValidationError::InvalidOpenId {
                    field: if scope == PanelScope::C2c {
                        "user_openids"
                    } else {
                        "group_openids"
                    },
                    index: 0,
                },
            ),
        ] {
            assert_eq!(request_with(openids).validate().unwrap_err(), expected);
        }
    }
    let boundary_panel = Panel {
        items: Some(vec![command.clone(); 20]),
        remark: Some("中".repeat(255)),
        version: Some(1),
    };
    assert!(boundary_panel.validate().is_ok());
    assert_eq!(serde_json::to_value(&boundary_panel).unwrap()["version"], 1);
    assert!(matches!(
        Panel {
            items: Some(vec![command.clone(); 21]),
            remark: None,
            version: None,
        }
        .validate(),
        Err(PanelValidationError::TooManyItems { count: 21 })
    ));

    let mut invalid_name = command.clone();
    invalid_name.name.push('a');
    assert!(matches!(
        Panel {
            items: Some(vec![invalid_name]),
            remark: None,
            version: None,
        }
        .validate(),
        Err(PanelValidationError::InvalidItem { index: 0, source })
            if matches!(source.as_ref(), PanelValidationError::TextTooLong { maximum: 14, .. })
    ));
    let mut invalid_desc = command.clone();
    invalid_desc.desc.push('a');
    assert!(matches!(
        Panel {
            items: Some(vec![invalid_desc]),
            remark: None,
            version: None,
        }
        .validate(),
        Err(PanelValidationError::InvalidItem { index: 0, source })
            if matches!(source.as_ref(), PanelValidationError::TextTooLong { maximum: 30, .. })
    ));
    for (field, invalid_item) in [
        (
            "panel.items[].name",
            PanelItem {
                name: String::new(),
                ..command.clone()
            },
        ),
        (
            "panel.items[].desc",
            PanelItem {
                desc: "   ".to_owned(),
                ..command.clone()
            },
        ),
    ] {
        assert!(matches!(
            Panel {
                items: Some(vec![invalid_item]),
                remark: None,
                version: None,
            }
            .validate(),
            Err(PanelValidationError::InvalidItem { index: 0, source })
                if matches!(source.as_ref(), PanelValidationError::EmptyField { field: actual } if *actual == field)
        ));
    }
    assert!(matches!(
        Panel {
            items: None,
            remark: Some("中".repeat(256)),
            version: None,
        }
        .validate(),
        Err(PanelValidationError::CharacterLimitExceeded {
            length: 256,
            maximum: 255,
            ..
        })
    ));

    let mut command_with_link = command.clone();
    command_with_link.link = Some("https://example.com".to_owned());
    assert_eq!(
        Panel {
            items: Some(vec![command_with_link]),
            remark: None,
            version: None,
        }
        .validate()
        .unwrap_err(),
        PanelValidationError::InvalidItem {
            index: 0,
            source: Box::new(PanelValidationError::UnexpectedLink),
        }
    );
    let link_without_url = PanelItem {
        item_type: PanelItemType::Link,
        ..command.clone()
    };
    assert_eq!(
        Panel {
            items: Some(vec![link_without_url]),
            remark: None,
            version: None,
        }
        .validate()
        .unwrap_err(),
        PanelValidationError::InvalidItem {
            index: 0,
            source: Box::new(PanelValidationError::MissingLink),
        }
    );
    for link in [
        "http://example.com",
        " https://example.com",
        "https://example.com/has\u{00a0}space",
        "https://example.com/control\u{0085}path",
    ] {
        let invalid_link = PanelItem {
            item_type: PanelItemType::Link,
            link: Some(link.to_owned()),
            ..command.clone()
        };
        assert_eq!(
            Panel {
                items: Some(vec![invalid_link]),
                remark: None,
                version: None,
            }
            .validate()
            .unwrap_err(),
            PanelValidationError::InvalidItem {
                index: 0,
                source: Box::new(PanelValidationError::InvalidHttpsUrl),
            }
        );
    }

    assert!(
        PanelListRequest {
            scope: PanelScope::Dm,
            cursor: None,
            limit: Some(50),
        }
        .validate()
        .is_ok()
    );
    assert!(matches!(
        PanelListRequest {
            scope: PanelScope::Dm,
            cursor: None,
            limit: Some(51),
        }
        .validate(),
        Err(PanelValidationError::PageLimitOutOfRange { limit: 51 })
    ));

    let targets = UpdatePanelTargetsRequest {
        op: PanelTargetOperation::Add,
        user_openids: Some((0..20).map(|index| format!("user-{index}")).collect()),
        group_openids: None,
    };
    assert!(targets.validate().is_ok());
    let mut too_many_targets = targets.clone();
    too_many_targets
        .user_openids
        .as_mut()
        .unwrap()
        .push("user-20".to_owned());
    assert!(matches!(
        too_many_targets.validate(),
        Err(PanelValidationError::TooManyTargets { count: 21, .. })
    ));
    assert_eq!(
        UpdatePanelTargetsRequest {
            op: PanelTargetOperation::Del,
            user_openids: None,
            group_openids: None,
        }
        .validate()
        .unwrap_err(),
        PanelValidationError::MissingTargetObjects
    );
    for (openids, expected) in [
        (Vec::new(), PanelValidationError::MissingTargetObjects),
        (
            vec!["user 1".to_owned()],
            PanelValidationError::InvalidOpenId {
                field: "user_openids",
                index: 0,
            },
        ),
        (
            vec!["user-0".to_owned(), String::new()],
            PanelValidationError::EmptyOpenId {
                field: "user_openids",
                index: 1,
            },
        ),
        (
            vec!["user-0".to_owned(), "bad id".to_owned()],
            PanelValidationError::InvalidOpenId {
                field: "user_openids",
                index: 1,
            },
        ),
    ] {
        assert_eq!(
            UpdatePanelTargetsRequest {
                op: PanelTargetOperation::Del,
                user_openids: Some(openids),
                group_openids: None,
            }
            .validate()
            .unwrap_err(),
            expected
        );
    }
}

fn mock_api() -> Router {
    Router::new()
        .route("/app/getAppAccessToken", post(token))
        .with_state(Arc::new(Observations::default()))
}

#[tokio::test]
async fn panel_writes_never_replay_or_follow_redirects() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let app = mock_api().fallback(move || async move {
            observed.fetch_add(1, Ordering::SeqCst);
            (status, [("location", "/redirect"), ("retry-after", "13")])
        });
        let (client, task) = serve(app).await;
        let create = group_create();
        let targets = UpdatePanelTargetsRequest {
            op: PanelTargetOperation::Add,
            group_openids: create.group_openids.clone(),
            user_openids: None,
        };
        for error in [
            client.create_panel(&create).await.unwrap_err(),
            client
                .update_panel("id", &UpdatePanelRequest { panel: panel() })
                .await
                .unwrap_err(),
            client
                .update_panel_targets("id", &targets)
                .await
                .unwrap_err(),
            client.delete_panel("id").await.unwrap_err(),
        ] {
            assert!(
                matches!(error, ApiError::HttpStatus { status: actual, .. } if actual == status)
            );
            assert_eq!(
                error.retry_after(),
                Some(std::time::Duration::from_secs(13))
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
    }
}

#[tokio::test]
async fn retry_after_accepts_http_date_and_ignores_invalid_delays() {
    for (header, expected) in [
        (
            "Sun, 06 Nov 1994 08:49:37 GMT",
            Some(std::time::Duration::ZERO),
        ),
        (
            "Sunday, 06-Nov-94 08:49:37 GMT",
            Some(std::time::Duration::ZERO),
        ),
        ("Sun Nov  6 08:49:37 1994", Some(std::time::Duration::ZERO)),
        ("+42", None),
        ("18446744073709551615", None),
    ] {
        let app = mock_api().fallback(move || async move {
            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", header)])
        });
        let (client, task) = serve(app).await;
        let error = client.delete_panel("id").await.unwrap_err();
        assert!(matches!(
            error,
            ApiError::HttpStatus {
                status: StatusCode::TOO_MANY_REQUESTS,
                ..
            }
        ));
        assert_eq!(error.retry_after(), expected);
        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
    }
}

fn record(scope: &str, id: &str) -> Value {
    let target = if scope == "group" { "specific" } else { "all" };
    json!({"scope":scope, "panel_id":id, "target_type":target, "panel":{}, "version":1})
}

fn page(records: Vec<Value>, cursor: &str) -> Value {
    let mut result = json!({"next_cursor":cursor, "is_end":cursor.is_empty()});
    result["records"] = Value::Array(records);
    result
}

async fn inventory(
    pages: Vec<Value>,
    detail: Value,
) -> Result<Vec<qqbot_protocol::PanelDetail>, ApiError> {
    let pages = Arc::new(Mutex::new(std::collections::VecDeque::from(pages)));
    let app = mock_api()
        .route(
            "/v2/panels",
            get(
                move |Query(query): Query<HashMap<String, String>>| async move {
                    let scope = &query["scope"];
                    Json(if scope == "group" {
                        pages.lock().await.pop_front().unwrap()
                    } else {
                        page(vec![record(scope, scope)], "")
                    })
                },
            ),
        )
        .route(
            "/v2/panels/{id}",
            get(move |Path(id): Path<String>| async move {
                Json(match id.as_str() {
                    "c2c" | "channel" | "dm" => record(&id, &id),
                    _ => detail,
                })
            }),
        );
    let (client, task) = serve(app).await;
    let result = client.panel_inventory().await;
    task.abort();
    assert!(task.await.is_err_and(|error| error.is_cancelled()));
    result
}

#[tokio::test]
async fn inventory_rejects_pending_and_partial_pages() {
    for status in [StatusCode::ACCEPTED, StatusCode::PARTIAL_CONTENT] {
        let app = mock_api().fallback(move || async move {
            (
                status,
                Json(json!({"records":[],"next_cursor":"","is_end":true})),
            )
        });
        let (client, task) = serve(app).await;
        assert!(
            matches!(client.panel_inventory().await, Err(ApiError::HttpStatus {status: actual, ..}) if actual == status)
        );
        task.abort();
    }
}

#[tokio::test]
async fn inventory_decode_errors_identify_the_operation_and_scope() {
    let listed = record("group", "target");
    let mut detail = listed.clone();
    detail.as_object_mut().unwrap().remove("version");
    for (pages, detail, operation, missing_field) in [
        (vec![json!({"records":[]})], Value::Null, "list", "is_end"),
        (
            vec![json!({"next_cursor":"next", "is_end":false})],
            Value::Null,
            "list",
            "records",
        ),
        (
            vec![json!({"records":[listed], "is_end":false})],
            Value::Null,
            "list",
            "next_cursor",
        ),
        (
            vec![page(vec![listed.clone()], "")],
            detail,
            "detail",
            "version",
        ),
        (
            vec![page(vec![listed.clone()], "")],
            listed,
            "detail",
            "group_openids",
        ),
    ] {
        assert!(matches!(
            inventory(pages, detail).await,
            Err(ApiError::PanelDecode { operation: actual, scope: PanelScope::Group, source })
                if actual == operation && source.to_string().starts_with(&format!("missing field `{missing_field}`"))
        ));
    }
}

#[test]
fn final_pages_reject_null_records_and_cursors() {
    for page in [
        json!({"records":null, "is_end":true}),
        json!({"next_cursor":null, "is_end":true}),
    ] {
        assert!(serde_json::from_value::<qqbot_protocol::PanelPage>(page).is_err());
    }
}

#[tokio::test]
async fn inventory_checks_all_scopes_and_group_completeness() {
    let listed = record("group", "target");
    let pages = vec![page(vec![listed.clone()], "")];
    for count in [0, 999, 1000] {
        let mut detail = listed.clone();
        detail["user_openids"] = json!([]);
        detail["group_openids"] = json!((0..count).map(|n| n.to_string()).collect::<Vec<_>>());
        let result = inventory(pages.clone(), detail).await;
        if count == 1000 {
            assert!(matches!(
                result,
                Err(ApiError::PanelDecode { operation: "detail", scope: PanelScope::Group, source })
                    if source.to_string().contains("incomplete QQ panel group list")
            ));
        } else {
            let details = result.unwrap();
            assert_eq!(details.len(), 4);
            assert_eq!(details[1].group_openids.len(), count);
        }
    }
    for patch in [
        json!({}),
        json!({"group_openids":null}),
        json!({"group_openids":["a", "a"]}),
        json!({"group_openids":["bad id"]}),
        json!({"group_openids":[], "version":2}),
        json!({"group_openids":[], "panel_id":"unexpected"}),
        json!({"group_openids":[], "user_openids":["user"]}),
        json!({"group_openids":[], "panel":{"remark":"changed"}}),
    ] {
        let mut detail = listed.clone();
        detail
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        assert!(matches!(
            inventory(pages.clone(), detail).await,
            Err(ApiError::PanelDecode {
                operation: "detail",
                scope: PanelScope::Group,
                ..
            })
        ));
    }
}

#[tokio::test]
async fn inventory_rejects_bad_cursors_and_conflicting_records() {
    let listed = record("group", "target");
    let first = page(vec![listed.clone()], "next");
    for pages in [
        vec![page(vec![], "next")],
        vec![json!({"records":[listed], "next_cursor":"", "is_end":false})],
        vec![json!({"records":[listed], "next_cursor":"more", "is_end":true})],
        vec![page(vec![listed.clone()], " ")],
        vec![first.clone(), page(vec![record("group", "other")], "next")],
        vec![first.clone(), page(vec![listed.clone()], "")],
        vec![page(vec![record("group", "c2c")], "")],
        vec![page(vec![record("dm", "different")], "")],
    ] {
        assert!(matches!(
            inventory(pages, Value::Null).await,
            Err(ApiError::PanelDecode { operation: "list", scope: PanelScope::Group, source })
                if source.to_string().contains("QQ panel pagination")
                    || source.to_string().contains("QQ panel record")
        ));
    }
}

#[tokio::test]
async fn inventory_forwards_opaque_cursors_within_one_scope() {
    let app = mock_api()
        .route(
            "/v2/panels",
            get(|Query(query): Query<HashMap<String, String>>| async move {
                Json(
                    match (
                        query["scope"].as_str(),
                        query.get("cursor").map(String::as_str),
                    ) {
                        ("group", None) => page(vec![record("group", "first")], "+/=&"),
                        ("group", Some("+/=&")) => {
                            json!({"records":[record("group", "last")], "is_end":true})
                        }
                        (_, None) => json!({"is_end":true}),
                        _ => panic!("unexpected cursor"),
                    },
                )
            }),
        )
        .route(
            "/v2/panels/{id}",
            get(|Path(id): Path<String>| async move {
                let mut detail = record("group", &id);
                detail["group_openids"] = json!([id]);
                Json(detail)
            }),
        );
    let (client, task) = serve(app).await;
    let details = client.panel_inventory().await.unwrap();
    assert_eq!(details.len(), 2);
    assert_eq!(details[0].group_openids, ["first"]);
    assert_eq!(details[1].group_openids, ["last"]);
    task.abort();
    assert!(task.await.is_err_and(|error| error.is_cancelled()));
}

#[test]
fn panel_permissions_default_only_in_responses() {
    let response_items = json!([
        {"name":"report", "desc":"Report a problem", "type":"command"},
        {"name":"triage", "desc":"Review reports", "type":"command", "only_admin":true}
    ]);
    let mut listed = record("group", "target");
    listed["panel"]["items"] = response_items.clone();
    let record: qqbot_protocol::PanelRecord = serde_json::from_value(listed).unwrap();
    let items = record.panel.items.unwrap();
    assert!(!items[0].only_admin);
    assert!(items[1].only_admin);
    assert_eq!(
        serde_json::to_value(&items[0]).unwrap()["only_admin"],
        false
    );

    assert!(
        serde_json::from_value::<UpdatePanelRequest>(json!({"panel":{"items":response_items}}))
            .is_err()
    );
}

#[tokio::test]
async fn panel_create_does_not_replay_after_disconnect() {
    use axum::body::Body;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let app = mock_api().fallback(move |Json(_): Json<Value>| async move {
        observed.fetch_add(1, Ordering::SeqCst);
        // Close the connection before the advertised response has arrived.
        let partial = Body::from_stream(Body::from("{").into_data_stream());
        ([("content-length", "40")], partial)
    });
    let (client, task) = serve(app).await;
    assert!(matches!(
        client.create_panel(&group_create()).await,
        Err(ApiError::Request(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
    assert!(task.await.is_err_and(|error| error.is_cancelled()));
}

fn group_create() -> CreatePanelRequest {
    CreatePanelRequest {
        scope: PanelScope::Group,
        target_type: PanelTargetType::Specific,
        group_openids: Some(vec!["group".into()]),
        user_openids: None,
        panel: panel(),
    }
}

#[tokio::test]
async fn invalid_created_panel_ids_are_response_errors() {
    for id in ["", ".", "..", "with space", "bad\0id"] {
        let app = mock_api().fallback(move || async move { Json(json!({"panel_id":id})) });
        let (client, task) = serve(app).await;
        assert!(matches!(
            client.create_panel(&group_create()).await,
            Err(ApiError::Decode(_))
        ));
        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
    }
}

#[tokio::test]
async fn write_guard_prevents_upload_completion() {
    use qqbot_protocol::{DecimalBytes, UploadPartFinishRequest};

    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let app = mock_api().fallback(move || async move {
        observed.fetch_add(1, Ordering::SeqCst);
        StatusCode::NO_CONTENT
    });
    let (client, task) = serve(app).await;
    let checks = Arc::new(AtomicUsize::new(0));
    let guard = Arc::clone(&checks);
    let client = client.with_write_guard(move || {
        guard.fetch_add(1, Ordering::SeqCst);
        false
    });
    let client = client.with_write_guard(|| true);
    let part = UploadPartFinishRequest {
        upload_id: "upload-id".into(),
        part_index: 0,
        block_size: DecimalBytes::new("block_size", "5").unwrap(),
        md5: "d".repeat(32),
    };
    for result in [
        client.finish_group_upload_part("group", &part).await,
        client.finish_c2c_upload_part("user", &part).await,
    ] {
        assert!(matches!(result, Err(ApiError::InvalidRequest(_))));
    }
    assert_eq!(checks.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    task.abort();
    assert!(task.await.is_err_and(|error| error.is_cancelled()));
}

#[tokio::test]
async fn error_body_failures_preserve_http_status_and_retry_after() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    for (status, length) in [(429, 40), (401, 1_048_577)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            while !lines.next_line().await.unwrap().unwrap().is_empty() {}
            let response = format!(
                "HTTP/1.1 {status} Error\r\nContent-Length: {length}\r\nRetry-After: 60\r\nX-Tps-Trace-Id: trace\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            if status == 401 {
                let mut body = br#"{"code":401,"message":"too large"}"#.to_vec();
                body.resize(length, b' ');
                // The client can close as soon as it reads Content-Length.
                let _ = socket.write_all(&body).await;
            } else {
                socket.write_all(b"{").await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        let (client, task) = serve_with_api_url(mock_api(), Some(base_url)).await;
        let error = client.delete_panel("id").await.unwrap_err();
        assert_eq!(
            error.retry_after(),
            Some(std::time::Duration::from_secs(60))
        );
        assert!(
            matches!(error, ApiError::HttpStatus {status: actual, code: None, message: None, trace_id: Some(trace), ..} if actual.as_u16() == status && trace == "trace")
        );
        server.await.unwrap();
        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
    }
}
