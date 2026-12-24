use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, anyhow};
use axum::Router;
use clap::{Parser, ValueEnum};
use dom_smoothie::{Readability, TextMode};
use http::{HeaderName, HeaderValue, Method, header};
use mime::Mime;
use reqwest::{Client, StatusCode, redirect};
use rmcp::{
    Json, ServiceExt,
    handler::server::wrapper::Parameters,
    transport::{
        self, StreamableHttpServerConfig, StreamableHttpService,
        streamable_http_server::session::never::NeverSessionManager,
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tower_http::cors::{Any, CorsLayer};
use tracing_subscriber::EnvFilter;
use url::Url;

// Web Search DTOs

#[derive(Deserialize, JsonSchema)]
struct SearchInput {
    /// Search query
    query: String,

    /// List of active search categories. Common categories include "general",
    /// "images", "news", and "science". Usually does not need to be changed.
    /// Defaults to ["general"].
    categories: Option<Vec<String>>,

    /// Search language code. Common codes include "all", "es", and "en-US".
    /// Usually does not need to be changed. Defaults to "all".
    language: Option<String>,

    /// Results page number, 1-indexed. Defaults to 1.
    #[schemars(range(min = 1))]
    pageno: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
struct SearchOutput {
    /// Current result page number, 1-indexed
    pageno: usize,

    /// Next result page number or null if there are no more search results.
    /// Repeat `web_search` tool call with original parameters and `pageno` set
    /// to this value to retrieve more search results.
    next_pageno: Option<usize>,

    /// Search results
    results: Vec<SearchResult>,
}

#[derive(Serialize, JsonSchema)]
struct SearchResult {
    /// Page title
    title: String,

    /// Relevant content snippet
    content: String,

    /// Page URL
    url: String,
}

// Web Fetch DTOs

#[derive(Deserialize, JsonSchema)]
struct FetchInput {
    /// URL of resource.
    url: Url,

    /// Return raw contents. When false, this returns clean Markdown, which is
    /// almost always the desired result. When true, this returns text directly
    /// as-is. Defaults to false.
    raw: Option<bool>,
}

// SearXNG DTOs

#[derive(Deserialize)]
struct SearxngError {
    error: String,
}

#[derive(Deserialize)]
struct SearxngOutput {
    results: Vec<SearxngResult>,
}

#[derive(Deserialize)]
struct SearxngResult {
    title: String,
    content: String,
    url: String,
}

// MCP Tools

#[derive(Clone)]
struct WebTools {
    searxng_url: Url,
    searxng_client: Client,
    fetch_client: Client,
}

#[rmcp::tool_router(server_handler)]
impl WebTools {
    fn new(searxng_url: &Url, searxng_ignore_proxy: bool) -> Result<Self> {
        let mut url = searxng_url.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow!("Invalid SearXNG URL"))?
            .push("search");

        let mut searxng_client = Client::builder()
            .redirect(redirect::Policy::limited(5))
            .timeout(Duration::from_secs(10));
        if searxng_ignore_proxy {
            searxng_client = searxng_client.no_proxy();
        }

        Ok(Self {
            searxng_url: url,
            searxng_client: searxng_client
                .build()
                .context("Failed to initialize SearXNG client")?,
            fetch_client: Client::builder()
                .redirect(redirect::Policy::limited(5))
                .timeout(Duration::from_secs(10))
                .build()
                .context("Failed to initialize fetch client")?,
        })
    }

    /// Search the web using SearXNG. Use this to search for information beyond
    /// your knowledge cutoff. You should retrieve the current month and year
    /// and use it when searching for recent information or current events.
    #[rmcp::tool]
    async fn web_search(
        &self,
        Parameters(params): Parameters<SearchInput>,
    ) -> Result<Json<SearchOutput>, String> {
        let query = params.query;
        let categories = params
            .categories
            .unwrap_or_else(|| vec!["general".to_string()]);
        let language = params.language.unwrap_or_else(|| "all".to_string());
        let pageno = params.pageno.unwrap_or(1);

        let response = self
            .searxng_client
            .get(self.searxng_url.as_str())
            .query(&[
                ("q", query.as_str()),
                ("categories", categories.join(",").as_str()),
                ("language", language.as_str()),
                ("pageno", pageno.to_string().as_str()),
                ("format", "json"),
            ])
            .send()
            .await
            .map_err(|_| "Network or connection error, please retry")?;

        match response.status() {
            StatusCode::BAD_REQUEST => {
                let SearxngError { error } =
                    response.json().await.map_err(|_| "Unknown SearXNG error")?;
                Err(error)
            }

            StatusCode::FORBIDDEN => Err(
                "JSON format is disabled on SearXNG instance or MCP server misconfigured"
                    .to_string(),
            ),

            StatusCode::TOO_MANY_REQUESTS => {
                Err("Hit SearXNG instance rate limit, try again later".to_string())
            }

            StatusCode::OK => {
                let SearxngOutput { results } = response
                    .json()
                    .await
                    .map_err(|_| "SearXNG returned invalid JSON")?;

                Ok(Json(SearchOutput {
                    pageno,
                    next_pageno: if results.is_empty() {
                        None
                    } else {
                        pageno.checked_add(1)
                    },
                    results: results
                        .into_iter()
                        .map(|result| SearchResult {
                            title: result.title,
                            content: result.content,
                            url: result.url,
                        })
                        .collect(),
                }))
            }

            _ => Err("Unknown SearXNG error, please retry".to_string()),
        }
    }

    /// Fetch content from a URL and return its contents as Markdown or raw
    /// text. Truncates contents to the first 50 KiB. Use this to retrieve
    /// information from the web as needed.
    #[rmcp::tool]
    async fn web_fetch(
        &self,
        Parameters(params): Parameters<FetchInput>,
    ) -> Result<String, String> {
        let url = params.url;
        let raw = params.raw.unwrap_or(false);

        let mut response = self
            .fetch_client
            .get(url)
            .header(
                header::ACCEPT,
                "text/markdown, text/plain;q=0.9, text/html;q=0.8, */*;q=0.1",
            )
            .header(header::ACCEPT_LANGUAGE, "en-US, en;q=0.9, *;q=0.1")
            .header(header::USER_AGENT, "CrapzillaFetch/1.0.0")
            .send()
            .await
            .map_err(|_| "Network or connection error, please retry")?;

        if !response.status().is_success() {
            return Err(format!("Failed to fetch, status {}", response.status()));
        }

        let mut buffer = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Network or connection error, please retry")?
            && buffer.len() < 5242880
        {
            buffer.extend_from_slice(&chunk);
        }

        let mut contents = if !raw
            && let Some(content_type) = response.headers().get(header::CONTENT_TYPE)
            && let Ok(content_type) = content_type.to_str()
            && let Ok(mime) = content_type.parse::<Mime>()
            && mime.essence_str() == "text/html"
        {
            Readability::new(
                String::from_utf8_lossy_owned(buffer),
                Some(response.url().as_str()),
                Some(dom_smoothie::Config {
                    text_mode: TextMode::Markdown,
                    ..Default::default()
                }),
            )
            .map_err(|_| "Failed to parse HTML")?
            .parse()
            .map_err(|_| "Failed to parse HTML")?
            .text_content
            .to_string()
        } else {
            String::from_utf8_lossy_owned(buffer)
        };

        if contents.len() > 51200 - 13 {
            contents.truncate(contents.floor_char_boundary(51200 - 13));
            contents.push_str("\n\n[truncated]");
        }

        Ok(contents)
    }
}

/// Simple MCP server for web search
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Transport method
    #[arg(
        long,
        env = "MCP_WEB_TRANSPORT",
        value_enum,
        default_value_t = Transport::Stdio
    )]
    transport: Transport,

    /// Bind address for streamable HTTP transport
    #[arg(long, env = "MCP_WEB_ADDRESS", default_value = "127.0.0.1:8000")]
    address: SocketAddr,

    /// Logging level
    #[arg(long, env = "MCP_WEB_LOG", default_value = "info")]
    log: EnvFilter,

    /// Base URL for SearXNG instance
    ///
    /// Do not include the trailing `/search` in the path, this is
    /// automatically added. Scheme must be included.
    #[arg(long, env = "MCP_WEB_SEARXNG_URL")]
    searxng_url: Url,

    /// Ignore proxy configuration for SearXNG
    ///
    /// By default, SearXNG search queries follow proxy configuration in
    /// environment variables. However, some deployments may want to have only
    /// search queries ignore proxy configuration for one reason or another.
    #[arg(long, env = "MCP_WEB_SEARXNG_IGNORE_PROXY", default_value_t = false)]
    searxng_ignore_proxy: bool,

    /// Allowed hostnames or `host:port` for inbound `Host` validation
    ///
    /// By default, only loopback hosts are accepted. Non-local deployments
    /// should override this with their own hostnames. Setting this to `*` will
    /// disable validation entirely.
    #[arg(
        long,
        env = "MCP_WEB_ALLOWED_HOSTS",
        value_delimiter = ',',
        default_value = "localhost,127.0.0.1,::1"
    )]
    allowed_hosts: Vec<String>,

    /// Allowed browser origins for inbound `Origin` validation
    ///
    /// By default, this is set to `*`, which disables origin validation and
    /// allows all CORS requests. It is recommended to set this to a list of
    /// origins, which should include scheme, host, and any non-default port.
    #[arg(
        long,
        env = "MCP_WEB_ALLOWED_ORIGINS",
        value_delimiter = ',',
        default_value = "*"
    )]
    allowed_origins: Vec<String>,
}

#[derive(ValueEnum, Clone, Copy)]
enum Transport {
    Stdio,
    StreamableHttp,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt().with_env_filter(args.log).init();

    let tools = WebTools::new(&args.searxng_url, args.searxng_ignore_proxy)?;

    match args.transport {
        Transport::Stdio => {
            tools.serve(transport::stdio_pipes()).await?;
        }

        Transport::StreamableHttp => {
            let mut cors = CorsLayer::new()
                .allow_headers([
                    header::CONTENT_TYPE,
                    HeaderName::from_static("mcp-protocol-version"),
                    HeaderName::from_static("mcp-method"),
                    HeaderName::from_static("mcp-name"),
                ])
                .allow_methods([Method::POST]);
            let mut config = StreamableHttpServerConfig::default().with_legacy_session_mode(false);

            if args.allowed_hosts.iter().any(|host| host == "*") {
                config = config.disable_allowed_hosts();
            } else {
                config = config.with_allowed_hosts(args.allowed_hosts);
            }

            if args.allowed_origins.iter().any(|origin| origin == "*") {
                cors = cors.allow_origin(Any);
                config = config.disable_allowed_origins();
            } else {
                cors = cors.allow_origin(
                    args.allowed_origins
                        .iter()
                        .map(HeaderValue::try_from)
                        .collect::<Result<Vec<_>, _>>()?,
                );
                config = config.with_allowed_origins(args.allowed_origins);
            };

            let app = Router::new()
                .nest_service(
                    "/mcp",
                    StreamableHttpService::new(
                        move || Ok(tools.clone()),
                        NeverSessionManager::default().into(),
                        config,
                    ),
                )
                .layer(cors);

            let listener = TcpListener::bind(args.address).await?;
            axum::serve(listener, app).await?;
        }
    }

    Ok(())
}
