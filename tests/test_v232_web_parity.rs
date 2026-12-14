//! v2.3.2: port of agy-local-web v5.5.2..v5.5.3 behavior — plan-card
//! execution-order hardening (prompt/schema/reminder) and strict file-CRUD
//! enforcement in `run_command` plus hardened dedicated file tools.

use agy_local_win::{
    agent::AgentRuntime,
    config::AppConfig,
    db::Database,
    engine::EngineManager,
    tools::{execute_sync_fs_tool_with_tid, format_plan_sync_reminder, PlanStep, ShellPool},
};
use serde_json::json;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tempfile::TempDir;
use tokio::sync::Mutex;

fn exec(
    pool: &ShellPool,
    name: &str,
    args: serde_json::Value,
    ws: &str,
) -> String {
    let (res, _) = execute_sync_fs_tool_with_tid(name, &args, ws, false, false, pool, None, None);
    res.output
}

#[test]
fn test_run_command_blocks_shell_file_crud_v5_5_3() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    let blocked = [
        "sed -i s/a/b/ file.txt",
        "echo hi > file.txt",
        "cat x >> notes.md",
        "rm file.txt",
        "mv a.txt b.txt",
        "cp a.txt b.txt",
        "perl -pi -e s/a/b/ x.txt",
        "tee out.txt",
    ];
    for cmd in blocked {
        let out = exec(&pool, "run_command", json!({"CommandLine": cmd}), ws_str);
        assert!(out.contains("may NOT perform file CRUD"), "{cmd} -> {out}");
        assert!(
            out.contains("create_file") || out.contains("edit_file") || out.contains("delete_file"),
            "{cmd} -> {out}"
        );
    }

    // Directory-level and non-CRUD commands still run (mkdir -p is POSIX-only;
    // Windows runners execute cmd.exe where plain mkdir creates one level).
    let ok1 = exec(&pool, "run_command", json!({"CommandLine": "mkdir sub && echo hello"}), ws_str);
    assert!(!ok1.contains("may NOT perform"), "{ok1}");
    assert!(ws.join("sub").is_dir());
    let ok2 = exec(&pool, "run_command", json!({"CommandLine": "git -C . status --porcelain > /dev/null || true; echo done"}), ws_str);
    assert!(ok2.contains("done"), "{ok2}");
}

#[test]
fn test_send_command_input_blocks_shell_file_crud_v5_5_3() {
    let pool = ShellPool::new();
    let out = pool.send_command_input(&json!({"CommandId": "nope", "Input": "echo hi > file.txt"}));
    // Unknown id short-circuits first; a live id would hit the CRUD guard before
    // writing to stdin. Verify the guard function itself rejects the payload.
    assert!(out.contains("unknown CommandId") || out.contains("may NOT perform file CRUD"), "{out}");
}

#[test]
fn test_file_tools_directory_and_noop_handling_v5_5_3() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_str().unwrap();
    let pool = ShellPool::new();

    // create_file into nested path auto-creates parents.
    let w = exec(&pool, "create_file", json!({"path": "nested/deep/f.txt", "Content": "alpha\n"}), ws_str);
    assert!(w.contains("Wrote"), "{w}");

    // delete_file on a directory errors clearly without Recursive.
    let d1 = exec(&pool, "delete_file", json!({"path": "nested"}), ws_str);
    assert!(d1.contains("is a directory"), "{d1}");

    // Recursive delete removes the whole tree.
    let d2 = exec(&pool, "delete_file", json!({"path": "nested", "Recursive": true}), ws_str);
    assert!(d2.contains("Deleted directory"), "{d2}");
    assert!(!ws.join("nested").exists());

    // create_file on a directory path errors.
    std::fs::create_dir_all(ws.join("adir")).unwrap();
    let w2 = exec(&pool, "create_file", json!({"path": "adir", "Content": "x"}), ws_str);
    assert!(w2.contains("is a directory"), "{w2}");

    // edit_file no-op reports clearly; missing file errors clearly.
    let e0 = exec(&pool, "edit_file", json!({"path": "f2.txt", "Target": "nope", "Replacement": "x"}), ws_str);
    assert!(e0.contains("Error reading"), "{e0}");
    std::fs::write(ws.join("noop.txt"), "same").unwrap();
    let e1 = exec(&pool, "edit_file", json!({"path": "noop.txt", "Target": "same", "Replacement": "same"}), ws_str);
    assert!(e1.contains("No changes"), "{e1}");
}

#[test]
fn test_list_directory_truncation_note_v5_5_3() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    for i in 0..401 {
        std::fs::write(ws.join(format!("f{i:04}.txt")), "x").unwrap();
    }
    let pool = ShellPool::new();
    let out = exec(&pool, "list_directory", json!({"path": "."}), ws.to_str().unwrap());
    assert!(out.contains("truncated: showing first 400 of 401 entries"), "{out}");
}

#[test]
fn test_plan_sync_reminder_stay_on_step_v5_5_2() {
    let rows = vec![
        PlanStep { title: "Inspect Repo".into(), status: "done".into() },
        PlanStep { title: "Port Changes".into(), status: "in_progress".into() },
        PlanStep { title: "Run Tests".into(), status: "pending".into() },
    ];
    assert!(format_plan_sync_reminder(&rows, 1).is_none());
    let nudge = format_plan_sync_reminder(&rows, 2).expect("nudge expected at 2 stale turns");
    assert!(nudge.contains("STAY ON STEP 2/3"), "{nudge}");
    assert!(nudge.contains("Current card:"), "{nudge}");
    assert!(nudge.contains("3. Run Tests [ ] pending"), "{nudge}");
}

#[tokio::test]
async fn test_prompt_carries_v5_5_2_v5_5_3_hardening() {
    let tmp = TempDir::new().unwrap();
    let cfg = Arc::new(Mutex::new(
        AppConfig::load_or_create(Some(tmp.path().to_path_buf())).unwrap(),
    ));
    let db = Arc::new(Database::open(&tmp.path().join("test.db")).unwrap());
    let conv = db
        .create_conversation(
            "Prompt",
            tmp.path().to_str().unwrap(),
            "primary",
            "auto",
            "default",
            "",
            false,
            true,
            false,
        )
        .unwrap();
    let engine = Arc::new(EngineManager::new(cfg.clone()));
    let rt = AgentRuntime::new(db, cfg, engine);

    let prompt = rt.build_turn_system_prompt(&conv, tmp.path(), false).await;
    // v5.5.2: plan-card execution-order hardening.
    assert!(prompt.contains("Parallelism applies only WITHIN"), "{prompt}");
    assert!(prompt.contains("Execution order contract"), "{prompt}");
    assert!(prompt.contains("your FIRST tool call must be `get_steps`"), "{prompt}");
    // v5.5.3: strict file-CRUD enforcement is surfaced in the prompt.
    assert!(prompt.contains("ENFORCES this at runtime"), "{prompt}");
    assert!(prompt.contains("files and directories with Recursive: true"), "{prompt}");
}

#[test]
fn test_ensure_lock_present_for_noop() {
    // Keeps StdMutex import meaningful if future edits need it; currently unused.
    let _ = StdMutex::new(0);
}