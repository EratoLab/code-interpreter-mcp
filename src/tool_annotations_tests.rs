use super::*;
use crate::mcp_test_server::McpTestServer;
use serde_json::{Value, json};

const TOOLS: [&str; 5] = [
    "get_code_snippet",
    "get_master_file",
    "list_code_snippets",
    "list_master_file",
    "run_python_code",
];

// Hosts such as Erato decide from these hints whether to ask before a call:
// with all of them declared, a read-only, non-destructive, closed-world tool
// runs without an approval card. run_python_code is open-world exactly when
// Python can reach a host; the catalog tools never can.
#[tokio::test]
async fn tools_list_declares_hints_for_closed_and_open_network() {
    for (network, open_world) in [
        // Packages preinstalled, no downloads: the sandbox reaches no host.
        ("runtime_package_installation = false", false),
        (
            "runtime_package_installation = false\nallowed_hosts = [' ']",
            false,
        ),
        // Runtime installation without package hosts reaches no host either.
        ("runtime_package_installation_allowed_hosts = []", false),
        // Defaults: runtime installation from the Pyodide CDN and PyPI.
        ("", true),
        (
            "runtime_package_installation = false\nallowed_hosts = ['downloads.example']",
            true,
        ),
    ] {
        let config: AppConfig =
            toml::from_str(&format!("{network}\n[master_files]\nenabled = true\n")).unwrap();
        let (runtime, _worker) = PyodideRuntime::test_pool();
        let server = CodeInterpreterMcpServer::with_runtime(
            &config,
            runtime,
            config.input_limits.validate().unwrap(),
        );
        let mcp = McpTestServer::start(&config, server).await;
        let response = mcp.request("tools/list", Value::Null).await;
        let tools = response["result"]["tools"].as_array().unwrap();
        let mut names: Vec<_> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        names.sort();
        assert_eq!(names, TOOLS, "{network:?}");
        for tool in tools {
            assert_eq!(
                tool["annotations"],
                json!({
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": open_world && tool["name"] == "run_python_code",
                }),
                "{network:?}: {}",
                tool["name"]
            );
        }
    }
}
