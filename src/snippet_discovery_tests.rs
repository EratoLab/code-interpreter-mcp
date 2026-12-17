use super::*;
use crate::mcp_test_server::McpTestServer;
use serde_json::{Value, json};

const CATALOG: &str = r#"
[code_snippets.snippets.convert]
title = "Convert DOCX to PDF"
description = "Convert a document"
tags = ["pdf", "docx", "provider_a"]
code_snippet = "pass"
[code_snippets.snippets.read]
title = "Read PDF"
description = "Extract text"
tags = ["pdf", "read"]
code_snippet = "pass"
[code_snippets.snippets.hidden]
title = "Convert DOCX to PDF"
description = "Excluded"
tags = ["read", "docx", "hidden"]
code_snippet = "pass"
"#;

#[tokio::test]
async fn discovery_uses_only_the_visible_catalog() {
    for (settings, catalog, guidance, tags) in [
        ("enabled = false", CATALOG, false, ""),
        ("", "", false, ""),
        ("include_snippet_tags = ['missing']", CATALOG, false, ""),
        (
            "",
            "[code_snippets.snippets.plain]\ntitle='Plain'\ndescription='Plain'\ncode_snippet='pass'",
            true,
            "",
        ),
        (
            "include_snippet_ids = ['convert']\ninclude_snippet_tags = ['read']\nexclude_snippet_ids = ['hidden']",
            CATALOG,
            true,
            "\n\n# Available snippet tags\n\npdf, docx, provider_a, read.",
        ),
    ] {
        let config: AppConfig = toml::from_str(&format!(
            "preinstall_packages = ['numpy>=2']\n[code_snippets]\n{settings}\n{catalog}"
        ))
        .unwrap();
        let (runtime, _worker) = PyodideRuntime::test_pool();
        let server = CodeInterpreterMcpServer::with_runtime(
            &config,
            runtime,
            config.input_limits.validate().unwrap(),
        );
        let mcp = McpTestServer::start(&config, server).await;
        let response = mcp.request("tools/list", Value::Null).await;
        let tools = response["result"]["tools"].as_array().unwrap();
        let find = |name: &str| tools.iter().find(|t| t["name"] == name);
        let discovery = if guidance {
            format!("\n\n# Usage\n\n{SNIPPET_GUIDANCE}{tags}")
        } else {
            String::new()
        };
        assert_eq!(
            find("run_python_code").unwrap()["description"],
            format!(
                "# Overview\n\n{RUN_PYTHON_CODE_DESCRIPTION} Supports micropip.install() for compatible Python wheels.{discovery}\n\n# Pre-installed libraries\n\nnumpy."
            )
        );
        for name in ["list_code_snippets", "get_code_snippet"] {
            assert_eq!(find(name).is_some(), config.code_snippets.enabled);
        }
        if !config.code_snippets.enabled {
            continue;
        }
        let list = find("list_code_snippets").unwrap();
        assert!(
            list["description"]
                .as_str()
                .unwrap()
                .starts_with("Before the first Python run")
        );
        assert!(
            list["inputSchema"]["properties"]["search"]["description"]
                .as_str()
                .unwrap()
                .contains("DOCX convert to PDF")
        );
        let hits = mcp
            .call(
                "list_code_snippets",
                json!({"search":"DOCX convert to PDF"}),
            )
            .await;
        let hits = hits["result"]["structuredContent"]["snippets"]
            .as_array()
            .unwrap();
        let ids: Vec<_> = hits.iter().map(|s| s["id"].as_str().unwrap()).collect();
        if !guidance {
            assert!(ids.is_empty());
        } else if tags.is_empty() {
            assert_eq!(ids, ["plain"]);
        } else {
            assert_eq!(ids, ["convert", "read"]);
            let get = mcp.call("get_code_snippet", json!({"id":"convert"})).await;
            assert_eq!(
                get["result"]["structuredContent"]["snippet"]["tags"],
                json!(["pdf", "docx", "provider_a"])
            );
        }
        let hidden = mcp.call("get_code_snippet", json!({"id":"hidden"})).await;
        assert_eq!(
            hidden["result"]["structuredContent"],
            json!({"snippet":null})
        );
    }
}
