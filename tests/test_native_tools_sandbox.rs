//! Native tool execution + workspace sandbox confinement tests (split out of
//! tests/integration.rs).

#[tokio::test]
async fn test_native_tools_and_workspace_sandbox() {
    use agy_local_win::tools::{execute_tool, ShellPool};
    use serde_json::json;
    use tempfile::TempDir;

    let tmp = TempDir::new().unwrap();
    let ws = tmp.path();

    let pool = ShellPool::new();
    let w = execute_tool(
        "create_file",
        &json!({"path": "hello.py", "content": "print('a')\nprint('b')\nprint('c')\n"}),
        ws,
        false,
        &pool,
    )
    .await;
    assert!(w.output.contains("Wrote"));
    assert!(w.file_change.is_some());

    let r = execute_tool(
        "read_file",
        &json!({"AbsolutePath": ws.join("hello.py").to_string_lossy(), "StartLine": 2, "EndLine": 3}),
        ws,
        false,
        &pool,
    )
    .await;
    assert!(r.output.contains("2: print('b')"));
    assert!(!r.output.contains("1: print('a')"));

    let denied = execute_tool("read_file", &json!({"path": "/etc/passwd"}), ws, false, &pool).await;
    assert!(denied.output.contains("Error:") || denied.output.contains("outside active workspace"));
}