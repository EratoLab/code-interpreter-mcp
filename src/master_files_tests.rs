use super::*;
use serde_json::{Value, json};
use std::fs;

struct McpTestServer {
    client: reqwest::Client,
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl McpTestServer {
    async fn start(config: &AppConfig, server: CodeInterpreterMcpServer) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let router = http_router(config, server);
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        Self { client, url, task }
    }

    async fn request(&self, method: &str, mut params: Value) -> Value {
        let mut request = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", method);
        if let Some(name) = params["name"].as_str() {
            request = request.header("Mcp-Name", name);
        }
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let response = request.body(body.to_string()).send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        let payload = body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap_or(&body);
        let response: Value = serde_json::from_str(payload).unwrap();
        let expected = if response.get("error").is_some() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::OK
        };
        assert_eq!(status, expected, "{body}");
        response
    }

    async fn call(&self, name: &str, arguments: Value) -> Value {
        let mut params = json!({"name": name});
        if !arguments.is_null() {
            params["arguments"] = arguments;
        }
        self.request("tools/call", params).await
    }
}

impl Drop for McpTestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn master_file_discovery_and_calls_follow_enablement() {
    for (source, enabled) in [
        ("", false),
        ("[master_files]\nenabled = false", false),
        ("[master_files]\nenabled = true", true),
    ] {
        let config: AppConfig = toml::from_str(source).unwrap();
        let (runtime, _worker) = PyodideRuntime::test_pool();
        let server = CodeInterpreterMcpServer {
            runtime,
            code_snippets: config.code_snippets.clone(),
            master_files: Arc::new(config.master_files.visible_files()),
            search_min_hits: config.search.min_hits,
            input_limits: config.input_limits.validate().unwrap(),
            tool_router: CodeInterpreterMcpServer::configured_tool_router(&config),
        };
        let mcp = McpTestServer::start(&config, server).await;
        let response = mcp.request("tools/list", Value::Null).await;
        let tools = response["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["name"] == "run_python_code"));
        for name in ["list_master_file", "get_master_file"] {
            assert_eq!(tools.iter().any(|tool| tool["name"] == name), enabled);
        }

        let list = mcp.call("list_master_file", Value::Null).await;
        let get = mcp.call("get_master_file", json!({"id": "unknown"})).await;
        if enabled {
            assert_eq!(
                list["result"]["structuredContent"],
                json!({"master_files": []})
            );
            assert_eq!(get["result"]["isError"], true);
        } else {
            assert_eq!(list["error"]["message"], "tool not found");
            assert_eq!(get["error"]["message"], "tool not found");
        }
    }
}

#[tokio::test]
async fn master_file_can_round_trip_via_mcp_into_python() {
    const PPTX_MIME: &str =
        "application/vnd.openxmlformats-officedocument.presentationml.presentation";
    const POTX_MIME: &str = "application/vnd.openxmlformats-officedocument.presentationml.template";
    const FIXTURE: &[u8] = include_bytes!("fixtures/generic-master.pptx");
    const LIMIT_KB: usize = 32;

    let directory = std::env::temp_dir().join(format!("ermcp-master-mcp-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let fixture = directory.join("generic master.pptx");
    let template = directory.join("limit.POTX");
    let oversize = directory.join("oversize.pptx");
    fs::write(&fixture, FIXTURE).unwrap();
    fs::File::create(&template)
        .unwrap()
        .set_len((LIMIT_KB * BYTES_PER_KB) as u64)
        .unwrap();
    fs::File::create(&oversize)
        .unwrap()
        .set_len((LIMIT_KB * BYTES_PER_KB + 1) as u64)
        .unwrap();

    let mut config: AppConfig = toml::from_str(
        r#"
        runtime_package_installation = false
        [master_files]
        enabled = true
        include_master_file_ids = ["directory", "missing", "oversize", "template"]
        include_master_file_tags = ["presentation"]
        exclude_master_file_ids = ["excluded"]
        "#,
    )
    .unwrap();
    config.workers.prewarmed_workers = 0;
    config.input_limits.max_file_kb = LIMIT_KB;
    for (id, path) in [
        ("deck", fixture.clone()),
        ("directory", directory.clone()),
        ("missing", directory.join("missing.pptx")),
        ("oversize", oversize),
        ("excluded", fixture),
        ("template", template),
    ] {
        let deck = matches!(id, "deck" | "excluded");
        config.master_files.files.insert(
            id.into(),
            MasterFile {
                title: if deck { "Generic presentation" } else { id }.into(),
                path: path.to_str().unwrap().into(),
                description: deck.then(|| "A generic title slide.".into()),
                usage_instructions: deck.then(|| "Use this layout.\nSave under a new name.".into()),
                tags: if deck {
                    vec!["presentation".into()]
                } else {
                    vec![]
                },
            },
        );
    }
    let server = CodeInterpreterMcpServer::new(&config).await.unwrap();
    let mcp = McpTestServer::start(&config, server).await;

    let listing = mcp.call("list_master_file", json!({})).await;
    let entries = listing["result"]["structuredContent"]["master_files"]
        .as_array()
        .unwrap();
    let ids: Vec<_> = entries
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["deck", "directory", "missing", "oversize", "template"]
    );
    let summary = json!({
        "id": "deck",
        "title": "Generic presentation",
        "description": "A generic title slide.",
        "tags": ["presentation"]
    });
    assert_eq!(entries[0], summary);
    assert_eq!(
        entries[4],
        json!({"id": "template", "title": "template", "description": null, "tags": []})
    );

    let discovery = mcp.request("tools/list", Value::Null).await;
    let tool = discovery["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "get_master_file")
        .unwrap();
    let schema = &tool["outputSchema"];
    let item = &schema["properties"]["files"]["items"];
    let file_schema = match item["$ref"].as_str() {
        Some(reference) => schema
            .pointer(reference.strip_prefix('#').unwrap())
            .unwrap(),
        None => item,
    };
    let properties = file_schema["properties"].as_object().unwrap();
    let field = |annotation: &str| {
        properties
            .iter()
            .find(|(_, schema)| schema[annotation] == true)
            .map(|(name, _)| name.as_str())
            .unwrap()
    };
    let name_field = field("chat.erato/file_name_field");
    let content_field = field("chat.erato/file_content_field");
    assert_eq!(name_field, "path");
    assert_eq!(content_field, "content_base64");
    assert_eq!(properties[content_field]["contentEncoding"], "base64");

    let response = mcp.call("get_master_file", json!({"id": "deck"})).await;
    let details = &response["result"]["structuredContent"];
    let files = details["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert_eq!(file[name_field], "generic master.pptx");
    assert_eq!(file["mime_type"], PPTX_MIME);
    assert_eq!(
        BASE64
            .decode(file[content_field].as_str().unwrap())
            .unwrap(),
        FIXTURE
    );
    assert_eq!(
        details,
        &json!({
            "id": summary["id"],
            "title": summary["title"],
            "description": summary["description"],
            "tags": summary["tags"],
            "usage_instructions": "Use this layout.\nSave under a new name.",
            "files": [file],
        })
    );

    let response = mcp.call("run_python_code", json!({
        "code": "from pathlib import Path\nfrom zipfile import ZipFile\np = Path('/workspace/generic master.pptx')\nwith ZipFile(p) as deck:\n    assert b'Generic presentation master' in deck.read('ppt/slides/slide1.xml')\nPath('/workspace/roundtrip.pptx').write_bytes(p.read_bytes())",
        "files": [{"path": file[name_field], "content_base64": file[content_field]}],
    })).await;
    let python = &response["result"]["structuredContent"];
    assert_eq!(python["success"], true, "{response}");
    assert_eq!(python["files"][0]["path"], "roundtrip.pptx");
    assert_eq!(python["files"][0]["content_base64"], file[content_field]);

    let template = mcp.call("get_master_file", json!({"id": "template"})).await;
    let details = &template["result"]["structuredContent"];
    assert_eq!(details["description"], Value::Null);
    assert_eq!(details["usage_instructions"], Value::Null);
    assert_eq!(details["files"][0]["mime_type"], POTX_MIME);

    for (id, expected) in [
        ("excluded", "is not available in the catalog"),
        ("unknown", "is not available in the catalog"),
        ("directory", "could not be read as a regular file"),
        ("missing", "could not be read as a regular file"),
        (
            "oversize",
            "exceeds the per-file limit (input_limits.max_file_kb)",
        ),
    ] {
        let response = mcp.call("get_master_file", json!({"id": id})).await;
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert_eq!(
            response["result"]["content"][0]["text"],
            format!("Master file {id:?} {expected}")
        );
    }
    let response = mcp
        .call("get_master_file", json!({"id": "deck", "path": "override"}))
        .await;
    assert_eq!(response["result"]["isError"], true, "{response}");
    fs::remove_dir_all(directory).unwrap();
}
