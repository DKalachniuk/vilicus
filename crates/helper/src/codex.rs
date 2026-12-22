//! The local Codex CLI's launch arguments and main-thread hook events.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
};
use vilicus_protocol::ClaudeState;

use crate::claude::{ClaudeConfig, HookEvent, quoted};

const EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PermissionRequest",
    "PostToolUse",
    "Stop",
    "Interrupt",
    "SessionEnd",
];

/// Tracks the main thread across hook runs and helper restarts. Keep recently completed
/// turns so replaying a delayed prompt cannot reopen one of them.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Thread {
    turn: Option<String>,
    #[serde(default)]
    finished: Vec<String>,
    #[serde(default)]
    approvals: Vec<Option<String>>,
    #[serde(default)]
    retired_sessions: Vec<String>,
    #[serde(default)]
    last_start: u64,
}

impl Thread {
    pub fn decode(&mut self, input: &Value, session: &str, state: ClaudeState) -> HookEvent {
        let field = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
        let id = field("session_id");
        if id.is_empty() || !field("agent_id").is_empty() {
            return HookEvent::Other;
        }
        let event = field("hook_event_name");
        let source = field("source");
        // /resume can go back to a thread that another one replaced in this terminal.
        if self.retired_sessions.iter().any(|previous| previous == id)
            && !(event == "SessionStart" && source == "resume")
        {
            return HookEvent::Other;
        }
        if event == "SessionStart" {
            let initial =
                session.is_empty() && matches!(state, ClaudeState::Starting | ClaudeState::Idle);
            let started = input["vilicus_hook_created"].as_u64().unwrap_or_default();
            // /new and /clear can replace the main thread without an intervening end hook.
            if matches!(source, "startup" | "resume" | "fork" | "clear")
                && (initial || !session.is_empty() && id != session)
                && started >= self.last_start
            {
                self.retire(session);
                self.retired_sessions.retain(|previous| previous != id);
                self.last_start = started;
                return HookEvent::parse(input);
            }
            return HookEvent::Other;
        }
        if id != session || state == ClaudeState::Ended {
            return HookEvent::Other;
        }
        if event == "SessionEnd" {
            self.retire(session);
            return HookEvent::CodexThreadEnded;
        }
        let turn = field("turn_id");
        if event == "UserPromptSubmit" {
            return if self.start_turn(turn) {
                HookEvent::parse(input)
            } else {
                HookEvent::Other
            };
        }
        if turn.is_empty() || self.turn.as_deref() != Some(turn) {
            return HookEvent::Other;
        }
        match event {
            "Stop" | "Interrupt" => {
                self.finish_turn();
                if event == "Interrupt" {
                    HookEvent::Interrupted
                } else {
                    HookEvent::parse(input)
                }
            }
            "PermissionRequest" => {
                // Some approval paths omit an invocation ID. Hold those until the turn ends.
                let tool_id = input
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if !self.approvals.contains(&tool_id) {
                    self.approvals.push(tool_id);
                }
                let reason = input
                    .pointer("/tool_input/description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| field("tool_name"));
                HookEvent::Notification {
                    kind: "permission_prompt".into(),
                    message: format!(
                        "Codex needs approval in the terminal ({})",
                        crate::claude::collapse(reason, 200)
                    ),
                }
            }
            "PostToolUse" => {
                let Some(tool) = input.get("tool_use_id").and_then(Value::as_str) else {
                    return HookEvent::Other;
                };
                let before = self.approvals.len();
                self.approvals.retain(|id| id.as_deref() != Some(tool));
                if before == self.approvals.len() {
                    HookEvent::Other
                } else if self.approvals.is_empty() {
                    HookEvent::ResumedWork
                } else {
                    HookEvent::StillWaiting
                }
            }
            _ => HookEvent::Other,
        }
    }

    pub(crate) fn active_turn(&self) -> Option<&str> {
        self.turn.as_deref()
    }

    pub(crate) fn start_turn(&mut self, turn: &str) -> bool {
        if turn.is_empty()
            || self.active_turn() == Some(turn)
            || self.finished.iter().any(|id| id == turn)
        {
            return false;
        }
        self.finish_turn();
        self.turn = Some(turn.to_owned());
        true
    }

    pub(crate) fn finish_turn(&mut self) {
        self.approvals.clear();
        if let Some(previous) = self.turn.take() {
            self.finished.push(previous);
            if self.finished.len() > 32 {
                self.finished.remove(0);
            }
        }
    }

    fn retire(&mut self, session: &str) {
        self.approvals.clear();
        self.finished.clear();
        self.turn = None;
        if !session.is_empty() {
            self.retired_sessions.push(session.to_owned());
        }
    }
}

/// Read a bounded tail of whole JSONL records from the named thread's rollout.
fn rollout_tail(path: &Path, session: &str) -> Option<Vec<u8>> {
    const TAIL: u64 = 1024 * 1024;
    let name = path.file_name()?.to_str()?;
    if !path.is_absolute()
        || !name.starts_with("rollout-")
        || !name.ends_with(&format!("-{session}.jsonl"))
        || !fs::symlink_metadata(path).ok()?.is_file()
    {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let size = metadata.len();
    let start = size.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(size - start).read_to_end(&mut bytes).ok()?;
    // A writer may still be appending the newest event. Retry after its newline.
    if bytes.pop()? != b'\n' {
        return None;
    }
    if start != 0 {
        let first = bytes.iter().position(|b| *b == b'\n')?;
        bytes.drain(..=first);
    }
    Some(bytes)
}

/// Recover a missed terminal hook from the active thread's Codex rollout. Only a
/// complete lifecycle record for this turn can settle it. Tool output and assistant
/// messages can contain similar text before a turn has actually finished.
pub(crate) fn rollout_completion(path: &Path, session: &str, turn: &str) -> Option<HookEvent> {
    let bytes = rollout_tail(path, session)?;
    for line in bytes.rsplit(|b| *b == b'\n') {
        let entry: Value = serde_json::from_slice(line).ok()?;
        if entry["type"] != "event_msg" {
            continue;
        }
        let event = &entry["payload"];
        let Some(kind @ ("task_started" | "task_complete" | "turn_aborted")) =
            event["type"].as_str()
        else {
            continue;
        };
        // A newer turn's boundary supersedes any earlier completion.
        if event["turn_id"] != turn || kind == "task_started" {
            return None;
        }
        return Some(match (kind, event["last_agent_message"].as_str()) {
            ("task_complete", Some(reply)) => HookEvent::Stop {
                reply: reply.into(),
                background: None,
            },
            _ => HookEvent::Interrupted,
        });
    }
    None
}

/// Find the submitted text of the latest root turn. Repeated scheduled prompts are
/// identical across turns, so the user item must also fall within this Enter's window.
pub(crate) fn rollout_submit(
    path: &Path,
    session: &str,
    window: std::ops::RangeInclusive<u64>,
) -> Option<(String, String)> {
    let bytes = rollout_tail(path, session)?;
    let mut completed_turn = None;
    let mut submission = None;
    for line in bytes.rsplit(|b| *b == b'\n') {
        let entry: Value = serde_json::from_slice(line).ok()?;
        if entry["type"] != "event_msg" {
            continue;
        }
        let event = &entry["payload"];
        match event["type"].as_str() {
            Some("task_complete" | "turn_aborted") => {
                if completed_turn.is_some() || submission.is_some() {
                    return None;
                }
                completed_turn = Some(event["turn_id"].as_str()?.to_owned());
            }
            Some("item_completed") if event["item"]["type"] == "UserMessage" => {
                let turn = event["turn_id"].as_str()?;
                let at = event["started_at_ms"].as_u64()?;
                let [part] = event["item"]["content"].as_array()?.as_slice() else {
                    return None;
                };
                if submission.is_some()
                    || event["thread_id"] != session
                    || turn.is_empty()
                    || completed_turn.as_deref().is_some_and(|id| id != turn)
                    || !window.contains(&at)
                    || part["type"] != "text"
                {
                    return None;
                }
                submission = Some((turn.to_owned(), part["text"].as_str()?.to_owned()));
            }
            Some("task_started") => {
                return submission.filter(|(turn, _)| {
                    event["turn_id"] == turn.as_str() && event["root_turn_id"] == turn.as_str()
                });
            }
            _ => {}
        }
    }
    None
}

/// Build native argv once. ProcessStartInfo.Arguments also works on Windows PowerShell 5,
/// whose normal executable invocation loses embedded quotes in TOML config overrides.
pub(crate) fn command(
    cfg: &ClaudeConfig,
    exe: &std::path::Path,
    skip_permissions: bool,
    extras: &[String],
    user_args: &[String],
) -> String {
    // Keep the absolute executable and arguments visible when the user reviews /hooks.
    let launcher = if cfg!(windows) { "& " } else { "" };
    let script = format!(
        "{launcher}{} hook codex",
        quoted(&cfg.hook_exe.to_string_lossy())
    );
    let literal = toml::Value::String(script).to_string();
    let mut args = vec!["--no-daemon".to_owned()];
    if skip_permissions {
        args.push("--dangerously-bypass-approvals-and-sandbox".into());
    }
    args.extend(user_args.iter().cloned());
    for &event in EVENTS {
        let limit = if event == "SessionStart" {
            ",additionalContextLimit=0"
        } else {
            ""
        };
        args.push("-c".into());
        args.push(format!(
            "hooks.{event}=[{{hooks=[{{type='command',command={literal},commandWindows={literal},timeout=3{limit}}}]}}]"
        ));
    }
    args.extend(extras.iter().cloned());
    #[cfg(unix)]
    return format!(
        "export VILICUS_CODEX_SHELL=$$; {} {}; exit $?",
        quoted(&exe.to_string_lossy()),
        args.iter()
            .map(|arg| quoted(arg))
            .collect::<Vec<_>>()
            .join(" ")
    );
    #[cfg(windows)]
    windows_command(exe, &args)
}

#[cfg(windows)]
fn windows_command(exe: &std::path::Path, args: &[String]) -> String {
    let native = args
        .iter()
        .map(|arg| windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    // The npm shim forwards to its adjacent codex.js. Starting node directly preserves the
    // argv exactly, including TOML strings, without an extra cmd.exe parsing pass.
    format!(
        "$env:VILICUS_CODEX_SHELL=[string]$PID; try {{ \
         $cli={}; \
         $start=New-Object System.Diagnostics.ProcessStartInfo; \
         $start.UseShellExecute=$false; $start.WorkingDirectory=(Get-Location).ProviderPath; $start.FileName=$cli; $start.Arguments={}; \
         if ([IO.Path]::GetExtension($cli) -ieq '.cmd') {{ \
         $js=Join-Path (Split-Path -LiteralPath $cli) 'node_modules/@openai/codex/bin/codex.js'; \
         if (!(Test-Path -LiteralPath $js)) {{throw 'Cannot find the Codex npm entry point'}}; \
         $start.FileName=(Get-Command node.exe -CommandType Application -ErrorAction Stop).Source; \
         $start.Arguments='\x22'+$js+'\x22 '+$start.Arguments }}; \
         $app=[Diagnostics.Process]::Start($start); $app.WaitForExit(); exit $app.ExitCode \
         }} catch {{ Write-Host ('Cannot start Codex on this machine. Check the Codex CLI on PATH. '+$_.Exception.Message); exit 1 }}",
        quoted(&exe.to_string_lossy()),
        quoted(&native)
    )
}

/// Quote one native Windows argv element (backslashes before a quote or terminator double).
#[cfg(windows)]
fn windows_arg(text: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in text.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            out.extend(std::iter::repeat_n(
                '\\',
                if c == '"' { 2 * slashes + 1 } else { slashes },
            ));
            out.push(c);
            slashes = 0;
        }
    }
    out.extend(std::iter::repeat_n('\\', 2 * slashes));
    out.push('"');
    out
}

/// Parse the user-editable argument field using the same native Windows quoting rules.
/// A placeholder argv[0] avoids its special parsing rules for the user's first argument.
#[cfg(windows)]
pub(crate) fn arguments(text: &str) -> Result<Vec<String>, String> {
    use windows_sys::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};
    if text.contains('\0') {
        return Err("Codex arguments contain a NUL".into());
    }
    let wide: Vec<u16> = format!("codex {text}").encode_utf16().chain([0]).collect();
    let mut count = 0;
    // SAFETY: NUL-terminated input; on success the array has count NUL-terminated strings.
    unsafe {
        let argv = CommandLineToArgvW(wide.as_ptr(), &mut count);
        if argv.is_null() {
            return Err("Cannot parse the Codex arguments".into());
        }
        let mut args = Vec::new();
        for &ptr in &std::slice::from_raw_parts(argv, count as usize)[1..] {
            let mut len = 0;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            args.push(String::from_utf16_lossy(std::slice::from_raw_parts(
                ptr, len,
            )));
        }
        LocalFree(argv.cast());
        Ok(args)
    }
}

#[cfg(unix)]
pub(crate) fn arguments(text: &str) -> Result<Vec<String>, String> {
    if text.contains('\0') {
        return Err("Codex arguments contain a NUL".into());
    }
    shlex::split(text).ok_or_else(|| "Cannot parse the Codex arguments".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn skipping_codex_permissions_is_independent_of_hook_trust() {
        let cfg = ClaudeConfig::new("test".into(), "test".into(), "vilicus.exe".into());
        for skip in [false, true] {
            let line = command(
                &cfg,
                std::path::Path::new(r"C:\Codex\codex.exe"),
                skip,
                &[],
                &[],
            );
            assert_eq!(
                line.contains("--dangerously-bypass-approvals-and-sandbox"),
                skip
            );
            assert!(!line.contains("--dangerously-bypass-hook-trust"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn argv_round_trips_through_windows_native_quoting() {
        let args = [
            "",
            "--model",
            "a b",
            "it's mine",
            "C:\\a b\\",
            "a\\\"b",
            "x\n\u{00e9}",
        ];
        let text = args.map(windows_arg).join(" ");
        assert_eq!(arguments(&text).unwrap(), args);
    }

    #[test]
    fn rollout_submit_requires_a_fresh_user_item_in_the_latest_root_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-test-main.jsonl");
        let start = json!({"type":"event_msg","payload":{
            "type":"task_started","turn_id":"t","root_turn_id":"t"}});
        let item = json!({"type":"event_msg","payload":{
            "type":"item_completed","thread_id":"main","turn_id":"t","started_at_ms":42,
            "item":{"type":"UserMessage","content":[{"type":"text","text":"repeat"}]}}});
        let end = json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t"}});
        let write = |lines: &[&Value]| {
            let mut text = String::new();
            for line in lines {
                text.push_str(&line.to_string());
                text.push('\n');
            }
            fs::write(&path, text).unwrap();
        };
        let read = || rollout_submit(&path, "main", 40..=50);
        write(&[&start, &item, &end]);
        assert_eq!(read(), Some(("t".into(), "repeat".into())));
        assert_eq!(rollout_submit(&path, "main", 43..=60), None);
        assert_eq!(rollout_submit(&path, "main", 0..=41), None);
        for (pointer, value) in [
            ("/type", json!("response_item")),
            ("/payload/thread_id", json!("other")),
            ("/payload/turn_id", json!("child")),
            ("/payload/item/type", json!("AgentMessage")),
            (
                "/payload/item/content",
                json!([{"type":"text","text":"repeat"},{"type":"image"}]),
            ),
        ] {
            let mut other = item.clone();
            *other.pointer_mut(pointer).unwrap() = value;
            write(&[&start, &other]);
            assert_eq!(read(), None, "{pointer}");
        }
        write(&[&start, &item, &end, &start]);
        assert_eq!(read(), None);
        let mut child = start.clone();
        child["payload"]["root_turn_id"] = json!("parent");
        write(&[&child, &item]);
        assert_eq!(read(), None);
        fs::write(&path, format!("{start}\n{item}\n{{")).unwrap();
        assert_eq!(read(), None);
    }

    #[test]
    fn rollout_recovery_requires_the_latest_complete_boundary_for_the_active_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-test-main.jsonl");
        let line = |event, turn| {
            json!({"type":"event_msg","payload":{
                "type":event,"turn_id":turn,"last_agent_message":"answer"
            }})
            .to_string()
        };
        let complete = line("task_complete", "a");
        for text in [
            format!("{complete}\n{}\n", line("task_started", "b")),
            format!("{}\n", line("task_complete", "b")),
            format!("{complete}\n{{"),
            format!(
                "{}\n",
                json!({"type":"response_item","payload":{
                    "type":"task_complete","turn_id":"a","last_agent_message":"tool output"
                }})
            ),
        ] {
            fs::write(&path, text).unwrap();
            assert_eq!(rollout_completion(&path, "main", "a"), None);
        }
        fs::write(&path, format!("{complete}\n")).unwrap();
        assert_eq!(rollout_completion(&path, "other", "a"), None);
        fs::write(&path, format!("{}\n", line("turn_aborted", "a"))).unwrap();
        assert_eq!(
            rollout_completion(&path, "main", "a"),
            Some(HookEvent::Interrupted)
        );
    }

    #[test]
    fn resuming_an_earlier_codex_thread_follows_it_again() {
        let mut thread = Thread::default();
        let start = |id: &str, source: &str, created: u64| {
            json!({"hook_event_name":"SessionStart","session_id":id,"source":source,
                "vilicus_hook_created":created})
        };
        let prompt = |id: &str, turn: &str| {
            json!({"hook_event_name":"UserPromptSubmit","session_id":id,"turn_id":turn,
                "prompt":"go"})
        };
        let started = |event| matches!(event, HookEvent::SessionStart { .. });
        let submitted = |event| matches!(event, HookEvent::UserPromptSubmit { .. });
        let idle = ClaudeState::Idle;
        assert!(started(thread.decode(
            &start("a", "startup", 10),
            "",
            ClaudeState::Starting
        )));
        assert!(started(thread.decode(
            &start("b", "startup", 20),
            "a",
            idle
        )));
        // A resume of `a` that spooled before `b` started, and anything else about `a`.
        for late in [
            start("a", "resume", 15),
            start("a", "startup", 30),
            prompt("a", "t1"),
        ] {
            assert_eq!(thread.decode(&late, "b", idle), HookEvent::Other, "{late}");
        }
        // Back to `a`: its hooks count again, and those of `b` no longer do.
        assert!(started(thread.decode(&start("a", "resume", 30), "b", idle)));
        let mut thread: Thread =
            serde_json::from_slice(&serde_json::to_vec(&thread).unwrap()).unwrap();
        assert!(submitted(thread.decode(&prompt("a", "t2"), "a", idle)));
        assert_eq!(
            thread.decode(&prompt("b", "t3"), "a", idle),
            HookEvent::Other
        );
        assert_eq!(
            thread.decode(&start("b", "startup", 40), "a", idle),
            HookEvent::Other
        );
        assert!(started(thread.decode(&start("b", "resume", 50), "a", idle)));
    }

    #[test]
    fn codex_correlates_approvals_and_main_turns_across_restart() {
        let mut thread = Thread::default();
        let event = |name, turn| json!({"hook_event_name":name,"turn_id":turn,"session_id":"main"});
        let decode =
            |thread: &mut Thread, input: Value| thread.decode(&input, "main", ClaudeState::Working);
        let prompt = event("UserPromptSubmit", "a");
        assert!(matches!(
            decode(&mut thread, prompt.clone()),
            HookEvent::UserPromptSubmit { .. }
        ));
        let mut ask = event("PermissionRequest", "a");
        ask["tool_use_id"] = json!("one");
        assert!(matches!(
            decode(&mut thread, ask.clone()),
            HookEvent::Notification { .. }
        ));
        ask["tool_use_id"] = json!("two");
        decode(&mut thread, ask);
        let mut done = event("PostToolUse", "a");
        done["tool_use_id"] = json!("unrelated");
        assert_eq!(decode(&mut thread, done.clone()), HookEvent::Other);
        done["tool_use_id"] = json!("two");
        assert_eq!(decode(&mut thread, done.clone()), HookEvent::StillWaiting);
        let mut restored = serde_json::from_slice(&serde_json::to_vec(&thread).unwrap()).unwrap();
        done["tool_use_id"] = json!("one");
        assert_eq!(decode(&mut restored, done), HookEvent::ResumedWork);

        for mut invalid in [event("Stop", "old"), event("Stop", "a")] {
            if invalid["turn_id"] == "a" {
                invalid["session_id"] = json!("child");
            }
            assert_eq!(decode(&mut restored, invalid), HookEvent::Other);
        }
        assert_eq!(
            decode(&mut restored, event("Interrupt", "a")),
            HookEvent::Interrupted
        );
        assert_eq!(decode(&mut restored, event("Stop", "a")), HookEvent::Other);
        assert_eq!(decode(&mut restored, prompt), HookEvent::Other);
        let mut compact = event("SessionStart", "b");
        compact["source"] = json!("compact");
        assert_eq!(decode(&mut restored, compact), HookEvent::Other);
    }
}
