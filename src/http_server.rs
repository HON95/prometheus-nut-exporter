use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use lazy_static::lazy_static;
use regex::Regex;
use tokio::net::TcpListener;
use tokio::sync::broadcast::Receiver;
use url::form_urlencoded;

use crate::meta::{APP_NAME, APP_AUTHOR, APP_VERSION};
use crate::common::ErrorResult;
use crate::config::Config;
use crate::nut_client::scrape_nut;
use crate::openmetrics_builder::build_openmetrics_content;

const CONTENT_TYPE_TEXT: &str = "text/plain; charset=UTF-8";
const CONTENT_TYPE_OPENMETRICS: &str = "application/openmetrics-text; version=1.0.0; charset=UTF-8";
const CONTENT_TYPE_OPENMETRICS_BASE: &str = "application/openmetrics-text";

type Body = Full<Bytes>;

/// Time a client gets to send the request headers (slowloris protection).
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Time open connections get to finish on shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run_server(config: Config, mut shutdown_channel: Receiver<bool>) {
    // Bind to endpoint
    let endpoint = SocketAddr::new(config.http_address, config.http_port);
    log::info!("Binding to endpoint: http://{}", endpoint);
    let listener = match TcpListener::bind(&endpoint).await {
        Ok(listener) => listener,
        Err(err) => {
            log::error!("Server failed to bind to endpoint: {}", err);
            return;
        },
    };

    let graceful = GracefulShutdown::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, remote_addr) = match accepted {
                    Ok(x) => x,
                    Err(err) => {
                        log::error!("Failed to accept connection: {}", err);
                        continue;
                    },
                };
                let config2 = config.clone();
                let service = service_fn(move |request: Request<Incoming>| {
                    entrypoint(config2.clone(), request, remote_addr)
                });
                let connection = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(HEADER_READ_TIMEOUT)
                    .serve_connection(TokioIo::new(stream), service);
                let connection = graceful.watch(connection);
                tokio::spawn(async move {
                    if let Err(err) = connection.await {
                        log::debug!("Connection error from {}: {}", remote_addr, err);
                    }
                });
            },
            _ = shutdown_channel.recv() => break,
        }
    }

    // Let open requests finish
    tokio::select! {
        _ = graceful.shutdown() => {},
        _ = tokio::time::sleep(SHUTDOWN_TIMEOUT) => log::warn!("Timed out waiting for connections to close"),
    }
}

async fn entrypoint(config: Config, request: Request<Incoming>, remote_addr: SocketAddr) -> Result<Response<Body>, Infallible> {
    log::trace!("HTTP request from: {}", remote_addr);
    log::trace!("HTTP request URL: {}", request.uri().path());

    let metrics_path = &config.http_path;
    let is_method_get = request.method() == Method::GET;
    let path = request.uri().path();
    let response: Response<Body>;
    if path == "/" {
        if is_method_get {
            response = endpoint_home(&config);
        } else {
            response = endpoint_method_not_allowed();
        }
    } else if path == metrics_path {
        if is_method_get {
            response = endpoint_metrics(&config, &request).await;
        } else {
            response = endpoint_method_not_allowed();
        }
    } else {
        response = endpoint_not_found();
    }

    // Log request to console
    log::debug!("Request: {} {} {} {}", remote_addr, request.method(), request.uri().path(), response.status());

    Ok(response)
}

fn endpoint_home(config: &Config) -> Response<Body> {
    let mut content = String::new();
    let _ = writeln!(content, "{} version {} by {}.", APP_NAME, APP_VERSION, APP_AUTHOR);
    let _ = writeln!(content);
    let _ = writeln!(content, "Usage: {}?target=<target>", config.http_path);

    Response::builder().status(StatusCode::OK).body(Body::from(content)).unwrap()
}

fn endpoint_not_found() -> Response<Body> {
    Response::builder().status(StatusCode::NOT_FOUND).body(Body::from("Not found\n")).unwrap()
}

fn endpoint_method_not_allowed() -> Response<Body> {
    Response::builder().status(StatusCode::METHOD_NOT_ALLOWED).body(Body::from("Method not allowed\n")).unwrap()
}

async fn endpoint_metrics(config: &Config, request: &Request<Incoming>) -> Response<Body> {
    // Check for and parse target
    let usage_message = format!("Usage: {}?target=<target>", config.http_path);
    let target = match parse_target(request) {
        Ok(target) => target,
        Err(err) => return Response::builder().status(StatusCode::BAD_REQUEST).body(Body::from(format!("{}\n\n{}", err, usage_message))).unwrap(),
    };

    // Try to scrape NUT server
    let (upses, nut_version) = match scrape_nut(&target).await {
        Ok(x) =>  x,
        Err(err) => return Response::builder().status(StatusCode::SERVICE_UNAVAILABLE).body(Body::from(err.to_string())).unwrap(),
    };

    // Generate OpenMetrics output
    let content = build_openmetrics_content(&upses, &nut_version);

    // Set content type
    let mut content_type = CONTENT_TYPE_TEXT;
    if let Some(accept_header) = request.headers().get("accept") {
        if let Ok(accept_str) = accept_header.to_str() {
            if accept_str.contains(CONTENT_TYPE_OPENMETRICS_BASE) {
                content_type = CONTENT_TYPE_OPENMETRICS;
            }
        }
    }

    Response::builder().status(StatusCode::OK).header("Content-Type", content_type).body(Body::from(content)).unwrap()
}

fn parse_target(request: &Request<Incoming>) -> ErrorResult<String> {
    lazy_static! {
        // Match domain, IPv4 address or IPv6 addres, with optional port number
        static ref TARGET_PATTERN: Regex = Regex::new(r#"^(?P<host>\[[^\]]+\]|[^:]+)(?::(?P<port>[0-9]+))?$"#).unwrap();
    }

    let query_args: HashMap<String, String> = form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).into_owned().collect();
    let target_raw = match query_args.get("target") {
        Some(target_raw) => target_raw,
        None => return Err("Missing target.".into()),
    };

    let default_port = Config::DEFAULT_NUT_PORT.to_string();
    let target = match TARGET_PATTERN.captures(target_raw) {
        Some(captures) => {
            let host = captures.name("host").unwrap().as_str();
            let port = match captures.name("port") {
                Some(port) => port.as_str(),
                None => default_port.as_str(),
            };
            format!("{}:{}", host, port)
        },
        None => return Err("Malformed list element for VAR list query.".into()),
    };

    Ok(target)
}
