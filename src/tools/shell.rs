//! Cross-platform persistent terminals, background command pool, and ad-hoc shell runner.

use std::collections::HashMap;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use crate::util::lock_unpoison;

use super::truncate_chars;

const BG_OUTPUT_CAP: usize = 120_000;
/// Finished bg commands / idle persistent terminals older than this are pruned (1h window).
const BG_TASK_GRACE: Duration = Duration::from_secs(3600);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// v5.5.3: hard enforcement of the file-CRUD policy — detect shell commands that
/// perform file create/read/update/delete operations so `run_command` can reject
/// them with a pointer to the dedicated file tools (which the UI diff tracker
/// requires). Conservative: only fires on unambiguous CRUD shapes.
///
/// SCOPE CLARIFICATION (port of agy-local-web v5.5.9 P3-6): this is a *policy*
/// heuristic for steering the agent toward the dedicated file tools (UI diff
/// tracking), NOT a security boundary. A determined caller can trivially bypass
/// it (base64, `python -c`, alternate verbs). Security confinement is enforced
/// elsewhere (path canonicalization, workspace roots); do not rely on this
/// denylist to contain hostile input.
/// v5.6.7 (port): split a command into masked form where every single-quoted,
/// double-quoted, and heredoc body is replaced by spaces (byte-for-byte length
/// preserved so indices stay valid). Masking keeps the scanner from treating `>`
/// inside a string literal, a Python/awk one-liner, or a heredoc body as real
/// redirection.
fn mask_quoted_and_heredocs(cmd: &str) -> String {
    let bytes = cmd.as_bytes();
    let mut out = vec![b' '; bytes.len()];
    // Byte ranges masked by heredoc bodies. The default (`_`) branch must not
    // re-copy these positions from the original command text, or the masking is undone.
    let mut masked_ranges: Vec<(usize, usize)> = Vec::new();
    // Copy non-special regions verbatim; blank out quoted spans and heredoc bodies.
    let mut i = 0usize;
    while i < bytes.len() {
        // Heredoc detection MUST run before quote masking — an opener like
        // `<<'EOF'` or `<<"EOF"` contains quote characters, and masking them first
        // would swallow the `<<` operator so the body never gets masked.
        if bytes[i] == b'<' && i + 1 < bytes.len() && bytes[i + 1] == b'<' {
            let mut j = i + 2;
            // Allow an optional `-` (indent-suppressing heredoc) and whitespace.
            if j < bytes.len() && bytes[j] == b'-' {
                out[j] = b' ';
                j += 1;
            }
            while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                out[j] = b' ';
                j += 1;
            }
            // Consume the delimiter word, including any surrounding quotes.
            let start = j;
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b' ' | b'\t' | b'\n' | b'\r' | b'|' | b';' | b'&' | b'>' | b'<' | b'('
                )
            {
                out[j] = b' ';
                j += 1;
            }
            let raw_delim = &cmd[start..j.min(cmd.len())];
            let delim: &str = raw_delim.trim_matches(|c| c == '\'' || c == '"' || c == '\\');
            if !delim.is_empty() {
                // Skip to the end of the line holding the `<<DELIM` opener.
                let mut k = i;
                while k < bytes.len() && bytes[k] != b'\n' {
                    k += 1;
                }
                // Mask every following line until one equals the delimiter.
                let body_start = if k < bytes.len() { k + 1 } else { bytes.len() };
                let mut line_start = body_start;
                let mut body_end = body_start;
                while line_start < bytes.len() {
                    let mut line_end = line_start;
                    while line_end < bytes.len() && bytes[line_end] != b'\n' {
                        line_end += 1;
                    }
                    let line = cmd[line_start..line_end].trim();
                    if line == delim {
                        break;
                    }
                    for b in &mut out[line_start..line_end] {
                        *b = b' ';
                    }
                    body_end = line_end;
                    line_start = line_end + 1;
                }
                if body_end > body_start {
                    masked_ranges.push((body_start, body_end));
                }
            }
            i = j;
            continue;
        }
        match bytes[i] {
            b'\'' | b'"' => {
                let quote = bytes[i];
                out[i] = b' ';
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        out[i] = b' ';
                        out[i + 1] = b' ';
                        i += 2;
                        continue;
                    }
                    out[i] = b' ';
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'<' => {
                // A lone `<` (input redirect / process substitution): mask it so it
                // can never be mistaken for output redirection. Heredocs are already
                // handled above, so this branch only sees single-`<` cases.
                out[i] = b' ';
                i += 1;
            }
            _ => {
                // Skip positions already masked by a heredoc body — re-copying them
                // from the original text would undo the masking.
                if !masked_ranges.iter().any(|&(s, e)| i >= s && i < e) {
                    out[i] = bytes[i];
                }
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Container/image runtime binaries. Their `rm`/`rmi` operands name Docker objects
/// (containers, images), never workspace files, so they can never defeat the UI's
/// file-change tracking and must not be blocked by the file-CRUD policy.
const CONTAINER_RUNTIME_BINS: &[&str] = &["docker", "podman", "nerdctl", "docker-compose"];

/// True when the token at `idx` is a container-runtime invocation (allowing a leading
/// env assignment or `sudo`). Used to exempt `docker rm`/`docker rmi` from the
/// individual-file-removal rule.
fn is_container_runtime_token(toks: &[&str], idx: usize) -> bool {
    let base = toks[idx].rsplit('/').next().unwrap_or(toks[idx]);
    CONTAINER_RUNTIME_BINS.contains(&base)
}

pub(crate) fn detect_shell_file_crud(cmd: &str) -> Option<&'static str> {
    // v5.6.7 (port): scan the masked text (quotes/heredoc bodies blanked) so `>` inside a
    // string literal or inline script is not mistaken for redirection.
    let masked = mask_quoted_and_heredocs(cmd);
    // v5.6.7 (port): substring rules run on the MASKED text too, so `sed -i` / `tee ` inside
    // a quoted argument or heredoc body is not mistaken for a real write.
    let t = masked.as_str();
    let writes = [
        "sed -i",
        "sed -i ",
        "perl -i",
        "perl -pi",
        "echo >",
        "echo >>",
        "printf >",
        "tee ",
        "dd of=",
        "truncate -s",
    ];
    for w in writes {
        if t.contains(w) {
            return Some("in-place file modification (sed -i / perl -i / echo> / tee / dd)");
        }
    }
    // Redirection writes: `> file` or `>> file` to a real path. Allows /dev/null,
    // process substitution `>(...)`/`<(...)`, and heredocs `<<EOF`.
    // v5.6.7 (port): a leading fd assignment (`1>`, `2>`) is skipped so `1>/dev/null` is
    // recognised as the allowed /dev/null target rather than a write to file `1`.
    let bytes = masked.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'>' && i + 1 < bytes.len() {
            // Skip an fd prefix directly attached to `>` (e.g. `1>`, `2>>`).
            let mut k = i;
            while k > 0 && bytes[k - 1].is_ascii_digit() {
                k -= 1;
            }
            let mut j = i + 1;
            if bytes[j] == b'>' {
                j += 1;
            }
            while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                j += 1;
            }
            let target: String = bytes[j.min(bytes.len())..]
                .iter()
                .take_while(|c| {
                    !matches!(c, b' ' | b'\t' | b'&' | b'|' | b';' | b'\n' | b'<' | b'>')
                })
                .map(|c| *c as char)
                .collect();
            if !target.is_empty()
                && !target.starts_with('&')
                && !target.starts_with("/dev/")
                && !target.starts_with('(')
            {
                return Some("shell output redirection to a file (> / >>)");
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    // rm / mv / cp against files (allow rm -rf on non-file targets is still flagged;
    // directory removal via run_command is the documented escape hatch ONLY for
    // recursive trees, but rm of individual files must use delete_file).
    // v5.6.7 (port): tokenise the MASKED text so `cp` appearing inside a quoted string or
    // heredoc body is not treated as a file copy.
    let cp_toks: Vec<&str> = masked.split_whitespace().collect();
    let mut i = 0usize;
    while i < cp_toks.len() {
        let base = cp_toks[i].rsplit('/').next().unwrap_or(cp_toks[i]);
        if is_container_runtime_token(&cp_toks, i) {
            i += 1;
            continue;
        }
        if base == "cp" {
            return Some("file copy (cp) — use `read_file` + `create_file`");
        }
        i += 1;
    }
    let toks: Vec<&str> = masked.split_whitespace().collect();
    let mut i = 0usize;
    while i < toks.len() {
        let base = toks[i].rsplit('/').next().unwrap_or(toks[i]);
        // v5.6.7 (port): container runtimes manage Docker objects, not workspace files.
        if is_container_runtime_token(&toks, i) {
            i += 1;
            continue;
        }
        // v5.6.7 (port): `rm -r/-rf/--recursive/-fr` targets a tree, which the file tools
        // cannot do; it stays allowed. Checked per-invocation (not by substring) so
        // an unrelated command containing the text "rm -rf" does not suppress it.
        let is_tree_rm = toks[i + 1..].iter().take(4).any(|a| {
            matches!(
                *a,
                "-r" | "-rf" | "-fr" | "-R" | "-rF" | "--recursive" | "--recursive=ask"
            )
        });
        if base == "rm" && !is_tree_rm {
            // Block when ANY non-flag argument looks like an individual file.
            for arg in &toks[i + 1..] {
                if arg.starts_with('-') {
                    continue;
                }
                let abase = arg.rsplit('/').next().unwrap_or(arg);
                if abase.contains('.') && !arg.ends_with('/') {
                    return Some("individual file removal (rm file) — use `delete_file`");
                }
            }
        }
        if base == "mv" {
            return Some("file move/rename (mv) — use `create_file` + `delete_file`");
        }
        i += 1;
    }
    None
}

fn terminate_process_tree(pid: u32) {
    #[cfg(unix)]
    unsafe {
        let p = pid as i32;
        if libc::kill(-p, libc::SIGTERM) != 0 {
            let _ = libc::kill(p, libc::SIGTERM);
        }
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = cmd.status();
    }
}

/// Shell-quote a single argument safely for `/bin/bash`.
pub fn sh_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub struct PersistentTerm {
    pub child: Child,
    pub stdin: ChildStdin,
    pub output_buf: Arc<Mutex<String>>,
    pub last_cwd: String,
    pub created_at: Instant,
    pub last_used: Instant,
    pub exec_lock: Arc<Mutex<()>>,
}

#[derive(Clone, Default)]
pub struct ShellPool {
    terms: Arc<Mutex<HashMap<String, PersistentTerm>>>,
    bg_tasks: Arc<Mutex<HashMap<String, Arc<Mutex<BgCmdState>>>>>,
    /// v5.8.1 (port of agy-local-web v5.8.1): turn_id -> active background
    /// command IDs. Used to terminate a conversation's long-running shell
    /// commands when the user stops or steers the turn, without waiting for
    /// the shell's own synchronous wait deadline.
    turn_bg: Arc<Mutex<HashMap<String, std::collections::HashSet<String>>>>,
}

/// v5.8.1 (port): per-turn background-command registration guard.
/// `run_command` records each generated `CommandId` synchronously before
/// entering the wait loop, so `ShellPool::terminate_turn_bg` can kill the
/// child process immediately on cancel/steer. The registry entry is removed
/// when the tool call finishes. Owns a `ShellPool` clone (all fields are
/// `Arc`, so this is a cheap handle) so the scope can be moved into a
/// `spawn_blocking` closure.
#[derive(Clone)]
pub struct TurnShellScope {
    shell_pool: ShellPool,
    turn_id: String,
    bg_ids: Vec<String>,
}

impl TurnShellScope {
    pub fn new(shell_pool: &ShellPool, turn_id: &str) -> Self {
        Self {
            shell_pool: shell_pool.clone(),
            turn_id: turn_id.to_string(),
            bg_ids: Vec::new(),
        }
    }

    fn register_bg(&mut self, id: &str) {
        if self.bg_ids.iter().any(|x| x == id) {
            return;
        }
        self.bg_ids.push(id.to_string());
        if let Ok(mut guard) = self.shell_pool.turn_bg.lock() {
            guard
                .entry(self.turn_id.clone())
                .or_default()
                .insert(id.to_string());
        }
    }
}

impl Drop for TurnShellScope {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shell_pool.turn_bg.lock() {
            if let Some(set) = guard.get_mut(&self.turn_id) {
                for id in &self.bg_ids {
                    set.remove(id);
                }
                if set.is_empty() {
                    guard.remove(&self.turn_id);
                }
            }
        }
    }
}

pub struct BgCmdState {
    pub command: String,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    pub stdin: Option<ChildStdin>,
    pub pid: Option<u32>,
    pub created_at: Instant,
    pub finished_at: Option<Instant>,
}

fn spawn_pipe_reader<R, F>(pipe: Option<R>, mut append_chunk: F) -> Option<std::thread::JoinHandle<()>>
where
    R: Read + Send + 'static,
    F: FnMut(&str) + Send + 'static,
{
    let mut pipe = pipe?;
    Some(std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => {
                    if !pending.is_empty() {
                        let tail = String::from_utf8_lossy(&pending).into_owned();
                        append_chunk(&tail);
                    }
                    break;
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    let mut chunk = String::new();
                    while !pending.is_empty() {
                        match std::str::from_utf8(&pending) {
                            Ok(s) => {
                                chunk.push_str(s);
                                pending.clear();
                                break;
                            }
                            Err(e) => {
                                let valid = e.valid_up_to();
                                if valid > 0 {
                                    if let Ok(s) = std::str::from_utf8(&pending[..valid]) {
                                        chunk.push_str(s);
                                    }
                                }
                                if let Some(bad_len) = e.error_len() {
                                    chunk.push('\u{FFFD}');
                                    pending.drain(..valid + bad_len);
                                } else {
                                    if valid > 0 {
                                        pending.drain(..valid);
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    if !chunk.is_empty() {
                        append_chunk(&chunk);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }))
}

fn append_bounded_tail(buf: &mut String, chunk: &str, cap: usize) {
    buf.push_str(chunk);
    if buf.len() > cap {
        let target_drop = buf.len().saturating_sub(cap / 2);
        let mut drop_at = target_drop;
        while drop_at < buf.len() && !buf.is_char_boundary(drop_at) {
            drop_at += 1;
        }
        buf.drain(..drop_at);
    }
}

fn build_sync_shell_command(cmd: &str, cwd: &str) -> Command {
    #[cfg(unix)]
    let mut command = {
        let mut c = Command::new("/bin/bash");
        c.arg("-lc").arg(cmd).process_group(0);
        c
    };
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("cmd.exe");
        c.args(["/C", cmd]).creation_flags(CREATE_NO_WINDOW);
        c
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if Path::new(cwd).is_dir() {
        command.current_dir(Path::new(cwd));
    }
    command
}

fn build_persistent_shell(cwd: &str) -> Command {
    #[cfg(unix)]
    let mut c = {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c").arg("exec /bin/bash").process_group(0);
        cmd
    };
    #[cfg(windows)]
    let mut c = {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/Q", "/K"]).creation_flags(CREATE_NO_WINDOW);
        cmd
    };
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if Path::new(cwd).is_dir() {
        c.current_dir(Path::new(cwd));
    }
    c
}

impl ShellPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Prune finished bg tasks older than the grace window and exited/idle persistent terminals.
    pub fn sweep_bg_tasks(&self) {
        let mut pool = lock_unpoison(&self.bg_tasks);
        pool.retain(|_, s| {
            let g = lock_unpoison(s);
            !g.done
                || g.finished_at
                    .unwrap_or(g.created_at)
                    .elapsed()
                    < BG_TASK_GRACE
        });
        drop(pool);

        let mut terms_to_kill: Vec<PersistentTerm> = Vec::new();
        {
            let mut terms = lock_unpoison(&self.terms);
            let mut expired_tids = Vec::new();
            terms.retain(|tid, t| {
                if matches!(t.child.try_wait(), Ok(Some(_))) {
                    return false;
                }
                if t.last_used.elapsed() >= BG_TASK_GRACE {
                    expired_tids.push(tid.clone());
                }
                true
            });
            for tid in expired_tids {
                if let Some(t) = terms.remove(&tid) {
                    terms_to_kill.push(t);
                }
            }
        }
        for mut t in terms_to_kill {
            let pid = t.child.id();
            terminate_process_tree(pid);
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }

    pub fn kill_term(&self, tid: &str) {
        if let Some(mut t) = lock_unpoison(&self.terms).remove(tid) {
            let pid = t.child.id();
            terminate_process_tree(pid);
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }

    pub fn run(&self, args: &Value, workspace: &str) -> (String, Option<String>) {
        self.run_command(args, workspace, None)
    }

    pub fn run_command(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
    ) -> (String, Option<String>) {
        self.run_command_inner(args, workspace, default_persistent_id, None)
    }

    /// v5.8.1 (port): variant that registers generated background command IDs
    /// with the owning turn's `TurnShellScope`, so cancel/steer can terminate
    /// the child process immediately instead of waiting out the synchronous
    /// `WaitMsBeforeAsync` deadline.
    pub fn run_command_with_turn_scope(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
        turn_scope: Option<&mut TurnShellScope>,
    ) -> (String, Option<String>) {
        self.run_command_inner(args, workspace, default_persistent_id, turn_scope)
    }

    fn run_command_inner(
        &self,
        args: &Value,
        workspace: &str,
        default_persistent_id: Option<&str>,
        turn_scope: Option<&mut TurnShellScope>,
    ) -> (String, Option<String>) {
        let cmd = args
            .get("CommandLine")
            .or_else(|| args.get("command"))
            .or_else(|| args.get("cmd"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if cmd.is_empty() {
            return ("Error: CommandLine is required.".to_string(), None);
        }
        // v5.5.3: strict file-CRUD policy enforcement — shell file mutations are
        // rejected so the UI diff tracker always sees edits. Directory-level
        // operations (mkdir/rmdir/rm -rf trees/chmod/chown/git) remain allowed.
        if let Some(shape) = detect_shell_file_crud(cmd) {
            return (
                format!(
                    "Error: run_command may NOT perform file CRUD ({shape}). The UI's change tracking only sees dedicated file-tool edits. Use `create_file` (create/overwrite/append), `edit_file` (Target->Replacement edits), `delete_file` (single files), `read_file`, or `list_directory` instead. Directory operations (mkdir, rmdir, chmod, tree removal of build artifacts) are still allowed here."
                ),
                None,
            );
        }
        let cwd = args
            .get("Cwd")
            .or_else(|| args.get("cwd"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(workspace);
        let wait_ms = args
            .get("WaitMsBeforeAsync")
            .or_else(|| args.get("wait_ms"))
            .and_then(|v| v.as_u64())
            .unwrap_or(45_000)
            .clamp(200, 180_000);
        let req_tid = args
            .get("RequestedTerminalID")
            .or_else(|| args.get("terminal_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let run_persistent = args
            .get("RunPersistent")
            .or_else(|| args.get("run_persistent"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || req_tid.is_some();

        if run_persistent {
            let tid = req_tid
                .or(default_persistent_id)
                .map(|s| s.to_string())
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..10].to_string());
            let out = self.exec_persistent(&tid, cmd, cwd, wait_ms);
            return (out, Some(tid));
        }

        let mut command = build_sync_shell_command(cmd, cwd);
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => return (format!("Error starting command: {e}"), None),
        };

        let bg_id = Uuid::new_v4().simple().to_string()[..10].to_string();
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let state = Arc::new(Mutex::new(BgCmdState {
            command: cmd.to_string(),
            done: false,
            exit_code: None,
            output: String::new(),
            stdin,
            pid: Some(pid),
            created_at: Instant::now(),
            finished_at: None,
        }));
        lock_unpoison(&self.bg_tasks).insert(bg_id.clone(), state.clone());
        if let Some(scope) = turn_scope {
            scope.register_bg(&bg_id);
        }

        let out_handle = spawn_pipe_reader(stdout, {
            let st = state.clone();
            move |line| {
                let mut guard = lock_unpoison(&st);
                if guard.output.len() < BG_OUTPUT_CAP {
                    guard.output.push_str(line);
                }
            }
        });
        let err_handle = spawn_pipe_reader(stderr, {
            let st = state.clone();
            move |line| {
                let mut guard = lock_unpoison(&st);
                if guard.output.len() < BG_OUTPUT_CAP {
                    guard.output.push_str(line);
                }
            }
        });

        let st_wait = state.clone();
        std::thread::spawn(move || {
            let exit = child.wait().ok().and_then(|s| s.code());
            if let Some(h) = out_handle {
                let _ = h.join();
            }
            if let Some(h) = err_handle {
                let _ = h.join();
            }
            let mut guard = lock_unpoison(&st_wait);
            guard.done = true;
            guard.finished_at = Some(Instant::now());
            guard.pid = None;
            guard.exit_code = exit;
            guard.stdin = None;
        });

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            {
                let guard = lock_unpoison(&state);
                if guard.done {
                    let code = guard.exit_code.unwrap_or(-1);
                    let mut text = format!("Command exited with status {code}.\n");
                    if !guard.output.is_empty() {
                        text.push_str(&truncate_chars(&guard.output, 32_000));
                    } else {
                        text.push_str("(no output)");
                    }
                    drop(guard);
                    lock_unpoison(&self.bg_tasks).remove(&bg_id);
                    return (text, None);
                }
            }
            if Instant::now() >= deadline {
                let guard = lock_unpoison(&state);
                let preview = truncate_chars(&guard.output, 16_000);
                return (
                    format!(
                        "Command still running in background (CommandId: {bg_id}). Use `command_status` to check progress.\nOutput so far:\n{preview}"
                    ),
                    None,
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn exec_persistent(&self, tid: &str, cmd: &str, cwd: &str, wait_ms: u64) -> String {
        let exec_lock = {
            let mut pool = lock_unpoison(&self.terms);
            let needs_spawn = pool
                .get_mut(tid)
                .map(|t| t.child.try_wait().ok().flatten().is_some())
                .unwrap_or(true);
            if needs_spawn {
                let mut c = build_persistent_shell(cwd);
                if let Ok(mut child) = c.spawn() {
                    if let (Some(stdin), Some(stdout), Some(stderr)) =
                        (child.stdin.take(), child.stdout.take(), child.stderr.take())
                    {
                        let buf = Arc::new(Mutex::new(String::new()));
                        let _ = spawn_pipe_reader(Some(stdout), {
                            let b = buf.clone();
                            move |chunk| {
                                let mut g = lock_unpoison(&b);
                                append_bounded_tail(&mut g, chunk, BG_OUTPUT_CAP);
                            }
                        });
                        let _ = spawn_pipe_reader(Some(stderr), {
                            let b = buf.clone();
                            move |chunk| {
                                let mut g = lock_unpoison(&b);
                                append_bounded_tail(&mut g, chunk, BG_OUTPUT_CAP);
                            }
                        });
                        let lock = Arc::new(Mutex::new(()));
                        let now = Instant::now();
                        pool.insert(
                            tid.to_string(),
                            PersistentTerm {
                                child,
                                stdin,
                                output_buf: buf,
                                last_cwd: cwd.to_string(),
                                created_at: now,
                                last_used: now,
                                exec_lock: lock,
                            },
                        );
                    }
                }
            }
            let Some(term) = pool.get(tid) else {
                return format!("Error: failed to start persistent terminal {tid}");
            };
            term.exec_lock.clone()
        };

        let _term_serialize = lock_unpoison(&exec_lock);
        let marker = format!("__AGY_DONE_{}__", Uuid::new_v4().simple());
        let output_buf = {
            let mut pool = lock_unpoison(&self.terms);
            let Some(term) = pool.get_mut(tid) else {
                return format!("Error: failed to start persistent terminal {tid}");
            };
            term.last_used = Instant::now();
            lock_unpoison(&term.output_buf).clear();
            #[cfg(unix)]
            let script = format!("{cmd}\necho {marker}:$?\n");
            #[cfg(windows)]
            let script = format!("{cmd}\r\necho {marker}:%ERRORLEVEL%\r\n");
            if let Err(e) = term
                .stdin
                .write_all(script.as_bytes())
                .and_then(|_| term.stdin.flush())
            {
                return format!("Error writing to persistent terminal {tid}: {e}");
            }
            term.output_buf.clone()
        };

        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            {
                let text = lock_unpoison(&output_buf);
                if let Some(pos) = text.find(&marker) {
                    let body = text[..pos].trim_end();
                    let after = &text[pos + marker.len()..];
                    let code = after
                        .trim_start_matches(':')
                        .lines()
                        .next()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .unwrap_or(0);
                    return format!(
                        "TerminalID: {tid}\nExit code: {code}\n{}",
                        truncate_chars(body, 32_000)
                    );
                }
            }
            if let Some(status_opt) = {
                let mut pool = lock_unpoison(&self.terms);
                pool.get_mut(tid)
                    .and_then(|t| t.child.try_wait().ok().flatten())
            } {
                let code = status_opt.code().unwrap_or(-1);
                lock_unpoison(&self.terms).remove(tid);
                let text = lock_unpoison(&output_buf);
                return format!(
                    "TerminalID: {tid}\nExit code: {code}\n{}",
                    truncate_chars(text.trim_end(), 32_000)
                );
            }
            if Instant::now() >= deadline {
                let text = lock_unpoison(&output_buf);
                return format!(
                    "TerminalID: {tid} (still running after {wait_ms}ms)\n{}",
                    truncate_chars(&text, 16_000)
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn command_status(&self, args: &Value) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let Some(state) = lock_unpoison(&self.bg_tasks).get(id).cloned() else {
            return format!("Error: unknown CommandId '{id}'");
        };
        let wait_secs = args
            .get("WaitDurationSeconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(15)
            .min(120);
        if wait_secs > 0 {
            let deadline = Instant::now() + Duration::from_secs(wait_secs);
            while Instant::now() < deadline {
                if lock_unpoison(&state).done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let g = lock_unpoison(&state);
        let st = if g.done { "done" } else { "running" };
        let tail = truncate_chars(&g.output, 24_000);
        format!(
            "CommandId: {id}\nStatus: {st}\nExitCode: {}\nOutput:\n{tail}",
            g.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "running".to_string())
        )
    }

    pub fn send_command_input(&self, args: &Value) -> String {
        let id = args
            .get("CommandId")
            .or_else(|| args.get("command_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let Some(state) = lock_unpoison(&self.bg_tasks).get(id).cloned() else {
            return format!("Error: unknown CommandId '{id}'");
        };
        if let Some(shape) = detect_shell_file_crud(args.get("Input").and_then(|v| v.as_str()).unwrap_or("")) {
            return format!(
                "Error: send_command_input may NOT perform file CRUD ({shape}). Use the dedicated file tools (`create_file`, `edit_file`, `delete_file`) instead."
            );
        }
        let terminate = args
            .get("Terminate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if terminate {
            let pid_opt = {
                let g = lock_unpoison(&state);
                if g.done {
                    None
                } else {
                    g.pid
                }
            };
            if let Some(pid) = pid_opt {
                terminate_process_tree(pid);
                return format!("Terminated command {id}.");
            }
            return format!("Command {id} has already finished.");
        }
        let mut g = lock_unpoison(&state);
        let input = args.get("Input").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(stdin) = g.stdin.as_mut() {
            if let Err(e) = stdin.write_all(input.as_bytes()).and_then(|_| stdin.flush()) {
                return format!("Error sending input: {e}");
            }
            return format!("Sent {} bytes to command {id}.", input.len());
        }
        format!("Command {id} stdin is closed.")
    }

    pub fn bg_status_snapshot(&self, id: &str) -> Option<(bool, Option<i32>, String)> {
        let state = lock_unpoison(&self.bg_tasks).get(id).cloned()?;
        let g = lock_unpoison(&state);
        Some((g.done, g.exit_code, truncate_chars(&g.output, 24_000)))
    }

    pub fn terminate_bg(&self, id: &str) -> bool {
        let Some(state) = lock_unpoison(&self.bg_tasks).get(id).cloned() else {
            return false;
        };
        let pid_opt = {
            let g = lock_unpoison(&state);
            if !g.done {
                g.pid
            } else {
                None
            }
        };
        if let Some(pid) = pid_opt {
            terminate_process_tree(pid);
            true
        } else {
            false
        }
    }

    /// v5.8.1 (port): terminate every background command registered for `turn_id`
    /// (stop button or queue-steer on a turn stuck in a long `WaitMsBeforeAsync`
    /// synchronous wait). Returns the number of still-running commands killed.
    pub fn terminate_turn_bg(&self, turn_id: &str) -> usize {
        let ids: Vec<String> = match lock_unpoison(&self.turn_bg).get(turn_id) {
            Some(set) => set.iter().cloned().collect(),
            None => return 0,
        };
        let mut killed = 0usize;
        for id in ids {
            if self.terminate_bg(&id) {
                killed += 1;
            }
        }
        if let Ok(mut guard) = self.turn_bg.lock() {
            guard.remove(turn_id);
        }
        killed
    }
}

/// Async single-shot shell execution used by the web terminal runner endpoint.
pub async fn run_shell_command(command: &str, cwd: &Path) -> Result<String, String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err("Command is empty".to_string());
    }
    #[cfg(unix)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("/bin/bash");
        c.arg("-lc").arg(trimmed);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("cmd.exe");
        c.args(["/C", trimmed]).creation_flags(CREATE_NO_WINDOW);
        c
    };
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if cwd.is_dir() {
        cmd.current_dir(cwd);
    }
    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .map_err(|_| "Command timed out after 120s".to_string())?
        .map_err(|e| format!("Failed to spawn command: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err);
    }
    let truncated = truncate_chars(&text, 32_000);
    if out.status.success() {
        Ok(truncated)
    } else {
        let code = out.status.code().unwrap_or(-1);
        Err(if truncated.is_empty() {
            format!("Exit code {code}")
        } else {
            format!("{truncated}\n(exit code {code})")
        })
    }
}
