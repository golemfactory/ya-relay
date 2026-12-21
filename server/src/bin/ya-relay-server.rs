use clap::Parser;
use ya_relay_server::Config;

#[cfg(any(feature = "metrics", feature = "ui"))]
use ya_relay_server::metrics::register_metrics;

#[cfg(feature = "ui")]
mod ui {
    use actix_web::dev::Payload;
    use actix_web::http::header;
    use actix_web::{
        delete, get, http, post, web, FromRequest, HttpRequest, HttpResponse, Responder, Scope,
    };
    use futures::prelude::*;
    use metrics_exporter_prometheus::PrometheusHandle;
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use ya_relay_core::server_session::SessionId;
    use ya_relay_core::NodeId;
    use ya_relay_server::{
        AddrStatus, NodeEvent, NodeSelector, ServerControl, SessionManager, SessionRef,
    };

    // A cached response for a local caller must never reach a public viewer.
    fn uncached_json(value: impl Serialize) -> HttpResponse {
        HttpResponse::Ok()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .json(value)
    }

    #[derive(Serialize)]
    struct Status {
        sessions: usize,
        nodes: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        auth: Option<bool>,
    }

    #[get("/status")]
    async fn status(
        sm: web::Data<Arc<SessionManager>>,
        auth: Option<Authorization>,
    ) -> impl Responder {
        let sessions = sm.num_sessions();
        let nodes = sm.num_nodes();
        let auth = auth.map(|_| true);

        uncached_json(Status {
            sessions,
            nodes,
            auth,
        })
    }

    #[get("/events")]
    async fn events(sm: web::Data<Arc<SessionManager>>) -> impl Responder {
        let events = sm
            .events()
            .map(|event| {
                let event = match event {
                    NodeEvent::New(node_id) => format!("event: new-node\ndata: {node_id}\n\n"),
                    NodeEvent::Lost(node_id) => format!("event: lost-node\ndata: {node_id}\n\n"),
                    NodeEvent::Lag(n) => format!("event: drop\ndata: {n}\n\n"),
                };
                Ok::<_, actix_web::Error>(web::Bytes::from(event))
            })
            .boxed_local();

        HttpResponse::Ok()
            .append_header((header::CONTENT_TYPE, "text/event-stream"))
            .append_header((header::CACHE_CONTROL, "no-cache"))
            .streaming(events)
    }

    #[derive(Deserialize)]
    struct SessionsQuery {
        prefix: String,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct SessionInfo {
        seen: String,
        addr_status: String,
        #[serde(flatten)]
        local: Option<LocalSessionInfo>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct LocalSessionInfo {
        session_id: String,
        peer: SocketAddr,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        supported_encryptions: Vec<String>,
    }

    impl SessionInfo {
        fn from_ref(session_ref: Option<SessionRef>, auth: Option<&Authorization>) -> Option<Self> {
            session_ref.map(|session_ref| SessionInfo {
                local: auth.map(|_| LocalSessionInfo {
                    session_id: session_ref.session_id.to_string(),
                    peer: session_ref.peer,
                    supported_encryptions: session_ref.supported_encryptions.clone(),
                }),
                seen: format!("{:?}", session_ref.ts.age()),
                addr_status: match &*session_ref.addr_status.lock() {
                    AddrStatus::Unknown => "Unknown".to_owned(),
                    AddrStatus::Pending(ts) => format!("pending({:?})", ts.elapsed()),
                    AddrStatus::Invalid(ts) => format!("invalid({:?})", ts.elapsed()),
                    AddrStatus::Valid(ts) => format!("valid({:?})", ts.elapsed()),
                },
            })
        }
    }

    #[get("/nodes/{prefix}")]
    async fn nodes_list_prefix(
        sm: web::Data<Arc<SessionManager>>,
        query: web::Path<SessionsQuery>,
        auth: Option<Authorization>,
    ) -> Result<impl Responder, actix_web::Error> {
        let selector: NodeSelector = query
            .prefix
            .parse()
            .map_err(actix_web::error::ErrorBadRequest)?;

        let nodes: HashMap<NodeId, Vec<Option<SessionInfo>>> = sm
            .nodes_for(selector, 50)
            .into_iter()
            .map(|(node_id, sessions)| {
                let sessions = sessions
                    .into_iter()
                    .map(|s| SessionInfo::from_ref(s.upgrade(), auth.as_ref()))
                    .collect();
                (node_id, sessions)
            })
            .collect();

        Ok(uncached_json(nodes))
    }

    #[get("/sessions/{id}")]
    async fn session_get(
        sm: web::Data<Arc<SessionManager>>,
        query: web::Path<(String,)>,
        auth: Authorization,
    ) -> impl Responder {
        let session_id =
            SessionId::try_from(query.0.as_str()).map_err(actix_web::error::ErrorBadRequest)?;
        let session_info = SessionInfo::from_ref(sm.session(&session_id), Some(&auth));
        Ok::<_, actix_web::Error>(uncached_json(session_info))
    }

    #[delete("/sessions/{id}")]
    async fn session_remove(
        server_control: web::Data<ServerControl>,
        query: web::Path<(String,)>,
        _auth: Authorization,
    ) -> impl Responder {
        let session_id =
            SessionId::try_from(query.0.as_str()).map_err(actix_web::error::ErrorBadRequest)?;
        server_control
            .disconnect(session_id, false)
            .await
            .map_err(actix_web::error::ErrorInternalServerError)?;
        Ok::<_, actix_web::Error>(HttpResponse::NoContent().finish())
    }

    #[post("/sessions/{id}/check")]
    async fn session_check_ip(
        server_control: web::Data<ServerControl>,
        query: web::Path<(String,)>,
        _auth: Authorization,
    ) -> impl Responder {
        let session_id =
            SessionId::try_from(query.0.as_str()).map_err(actix_web::error::ErrorBadRequest)?;
        let r = server_control
            .check_ip(session_id)
            .await
            .map_err(actix_web::error::ErrorInternalServerError)?;
        Ok::<_, actix_web::Error>(web::Json(r))
    }

    struct Authorization {}

    impl FromRequest for Authorization {
        type Error = actix_web::Error;
        type Future = future::Ready<Result<Self, Self::Error>>;

        fn from_request(req: &HttpRequest, _payload: &mut Payload) -> Self::Future {
            if req
                .peer_addr()
                .map(|addr| addr.ip().is_loopback())
                .unwrap_or(false)
            {
                future::ready(Ok(Authorization {}))
            } else {
                future::ready(Err(actix_web::error::ErrorForbidden("denied")))
            }
        }
    }

    include!(concat!(env!("OUT_DIR"), "/ui.rs"));

    pub fn start_web_server(
        server: &ya_relay_server::Server,
        metrics_scrape_addr: SocketAddr,
        handle: PrometheusHandle,
    ) -> anyhow::Result<()> {
        let sessions = web::Data::new(server.sessions());
        let control = web::Data::new(server.control());

        let web_server = actix_web::HttpServer::new(move || {
            use actix_web::*;

            let handle2 = handle.clone();
            let handle = handle.clone();

            App::new()
                .app_data(sessions.clone())
                .app_data(control.clone())
                .service(nodes_list_prefix)
                .service(session_get)
                .service(session_remove)
                .service(session_check_ip)
                .service(status)
                .service(events)
                .route(
                    "/metrics",
                    web::get().to(move || future::ready(handle.render())),
                )
                .route("/", web::get().to(move || future::ready(handle2.render())))
                .service(scope())
        })
        .workers(1)
        .worker_max_blocking_threads(1)
        .disable_signals()
        .bind(metrics_scrape_addr)?
        .run();

        actix_rt::spawn(web_server);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use actix_web::{http::StatusCode, test, test::TestRequest, App};
        use ya_relay_server::Clock;

        fn session_manager() -> (Arc<SessionManager>, SessionRef) {
            let sm = SessionManager::new();
            let session = sm
                .new_session(
                    &Clock::now(),
                    SessionId::generate(),
                    "192.0.2.42:5678".parse().unwrap(),
                    NodeId::from([42; 20]),
                    vec![],
                    vec!["test-cipher".into()],
                    None,
                )
                .ok()
                .unwrap();
            sm.link_session(session.node_id, &session);
            (sm, session)
        }

        #[actix_rt::test]
        async fn public_ui_only_returns_public_session_fields() {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct PublicSession {
                seen: String,
                addr_status: String,
            }

            let (sm, session) = session_manager();
            let app = test::init_service(
                App::new()
                    .app_data(web::Data::new(sm))
                    .service(scope())
                    .service(events)
                    .service(nodes_list_prefix)
                    .service(session_get),
            )
            .await;
            let remote = "198.51.100.10:1234".parse().unwrap();
            for path in ["/ui/", "/events"] {
                let req = TestRequest::get().uri(path).peer_addr(remote).to_request();
                assert_eq!(test::call_service(&app, req).await.status(), StatusCode::OK);
            }
            for request in [
                TestRequest::get(),
                TestRequest::get().peer_addr(remote),
                TestRequest::get()
                    .peer_addr(remote)
                    .insert_header((header::FORWARDED, "for=127.0.0.1"))
                    .insert_header((header::X_FORWARDED_FOR, "127.0.0.1")),
            ] {
                let response =
                    test::call_service(&app, request.uri("/nodes/all").to_request()).await;
                assert_eq!(response.status(), StatusCode::OK);
                let nodes: HashMap<NodeId, Vec<PublicSession>> =
                    test::read_body_json(response).await;
                let info = &nodes[&session.node_id][0];
                assert!(!info.seen.is_empty());
                assert_eq!(info.addr_status, "Unknown");
            }
            let req = TestRequest::get()
                .uri(&format!("/sessions/{}", session.session_id))
                .peer_addr(remote)
                .to_request();
            assert_eq!(
                test::call_service(&app, req).await.status(),
                StatusCode::FORBIDDEN
            );
        }

        #[actix_rt::test]
        async fn loopback_clients_see_peer_addresses() {
            let (sm, session) = session_manager();
            let app = test::init_service(
                App::new()
                    .app_data(web::Data::new(sm))
                    .service(nodes_list_prefix)
                    .service(session_get),
            )
            .await;
            for peer in ["127.0.0.1:1234", "[::1]:1234"] {
                for path in [
                    "/nodes/all".to_string(),
                    format!("/sessions/{}", session.session_id),
                ] {
                    let req = TestRequest::get()
                        .uri(&path)
                        .peer_addr(peer.parse().unwrap())
                        .to_request();
                    let response = test::call_service(&app, req).await;
                    assert_eq!(response.status(), StatusCode::OK);
                    assert_eq!(
                        response.headers().get(header::CACHE_CONTROL).unwrap(),
                        "no-store"
                    );
                    let body = test::read_body(response).await;
                    let json = std::str::from_utf8(&body).unwrap();
                    assert!(json.contains(&session.peer.to_string()));
                    assert!(json.contains(&session.session_id.to_string()));
                    assert!(json.contains("test-cipher"));
                }
            }
        }
    }
}

#[cfg(all(not(feature = "ui"), feature = "metrics"))]
mod ui {
    use futures::future;
    use metrics_exporter_prometheus::PrometheusHandle;
    use std::net::SocketAddr;

    pub fn start_web_server(
        _server: &ya_relay_server::Server,
        metrics_scrape_addr: SocketAddr,
        handle: PrometheusHandle,
    ) -> anyhow::Result<()> {
        let web_server = actix_web::HttpServer::new(move || {
            use actix_web::*;

            let handle = handle.clone();

            App::new().route(
                "/metrics",
                web::get().to(move || future::ready(handle.render())),
            )
        })
        .workers(1)
        .worker_max_blocking_threads(1)
        .disable_signals()
        .bind(metrics_scrape_addr)?
        .run();

        actix_rt::spawn(web_server);
        Ok(())
    }
}

#[actix_rt::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    std::env::set_var(
        "RUST_LOG",
        std::env::var("RUST_LOG").unwrap_or_else(|_| "trace,mio=info".to_string()),
    );
    env_logger::Builder::new()
        .parse_default_env()
        .format_timestamp_millis()
        .init();

    let args = Config::parse();

    #[cfg(any(feature = "metrics", feature = "ui"))]
    let handle = register_metrics();

    let server = ya_relay_server::run(&args).await?;

    #[cfg(any(feature = "metrics", feature = "ui"))]
    ui::start_web_server(&server, args.metrics_scrape_addr, handle)?;

    log::info!("started");

    let _a = tokio::signal::ctrl_c().await;
    if let Some(state_dir) = &args.state_dir {
        log::info!("saving state to {state_dir:?}");
        server.save_state(state_dir)?;
    }
    Ok(())
}
