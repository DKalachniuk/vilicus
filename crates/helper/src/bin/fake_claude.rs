//! A fake `claude` for tests; never shipped (`build-release.ps1` builds `-p vilicus` only).
//!
//! It takes Claude Code's own flags (`--dangerously-skip-permissions`, `--settings <file>`,
//! `--append-system-prompt-file <file>`, `--mcp-config <file>`) and runs the hooks of the
//! `--settings` file as Claude Code does: each command with its arguments, the event's JSON
//! (`session_id`, `transcript_path`, `cwd`, `hook_event_name` and the event's own fields) on
//! its stdin, waiting for it to end.
//!
//! Input is raw (no line input, no echo, virtual-terminal input), with bracketed paste on as
//! Claude has it: the paste markers are removed, line breaks kept as `\n`, and Enter outside a
//! paste submits. It prints `fake-claude ready`, then `> `, and for each prompt `you: <prompt>`
//! and `claude: <reply>`. Esc while it works interrupts, with no Stop. `/exit` sends SessionEnd
//! (`prompt_input_exit`) and exits 0.
//!
//! Its own flags:
//! - `--fake-hook`: be the hook instead (`vilicus hook`'s `run_hook`, 1 s);
//! - `--fake-trust`: ask `Trust this folder? 1 = yes` first (`1` and Enter go on, anything else
//!   exits);
//! - `--fake-reply <text>`: the reply (default `fake reply to: <prompt>`);
//! - `--fake-work-ms <n>`: from prompt to Stop (default 200);
//! - `--fake-die-after <n>`: exit after `n` turns, with no SessionEnd;
//! - `--fake-ask`: after a prompt, send the Notification `permission_prompt` and wait for `y`
//!   and Enter;
//! - `--fake-submit-gate <file>`: retain the draft on Enter until the file exists;
//! - `--fake-deaf`: ignore all input (it is still shown);
//! - `--fake-idle-ms <n>`: after an Esc interrupt, send Notification `idle_prompt` after `n` ms
//!   (default 1000);
//! - `--fake-background-ms <n>`: the first turn's Stop lists a running task in
//!   `background_tasks`, as Claude Code does; `n` ms later the task's `<task-notification>` is
//!   submitted as the next prompt, and that turn's Stop lists none;
//! - `--fake-log <file>`: append a line per argument (`arg: <arg>`), per prompt (`prompt:
//!   <text, \n as ⏎>`) and per Esc (`interrupted`).

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    fake::main()
}

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
mod fake {
    use std::{
        collections::{HashMap, VecDeque},
        fs::OpenOptions,
        io::{Read, Write},
        path::{Path, PathBuf},
        process::{Command, ExitCode, Stdio},
        sync::mpsc::{self, Receiver, RecvTimeoutError},
        thread,
        time::{Duration, Instant},
    };

    use serde_json::{Value, json};
    use vilicus_helper::hook::{HookEnv, run_hook};
    use vilicus_protocol::Uuid;
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
        GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    /// `--fake-background-ms`: the task's id and the prompt Claude Code submits when it ends.
    const BACKGROUND_ID: &str = "bfake0001";
    const BACKGROUND_NOTIFICATION: &str = "<task-notification>\n<task-id>bfake0001</task-id>\n\
        <status>completed</status>\n<summary>Background command \"Fake background task\" \
        completed (exit code 0)</summary>\n</task-notification>";

    /// How long a lone Esc waits for the rest of an escape sequence.
    const ESC_WAIT: Duration = Duration::from_millis(30);

    #[derive(Default)]
    struct Options {
        hook: bool,
        initial_prompt: Option<String>,
        codex_hooks: Vec<String>,
        settings: Option<PathBuf>,
        trust: bool,
        reply: Option<String>,
        work: Option<u64>,
        die_after: Option<u32>,
        ask: bool,
        deaf: bool,
        submit_gate: Option<PathBuf>,
        idle: Option<u64>,
        background: Option<u64>,
        log: Option<PathBuf>,
    }

    fn parse(args: &[String]) -> Options {
        let mut o = Options::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().cloned().unwrap_or_default();
            match arg.as_str() {
                "--" => {
                    o.initial_prompt = args.next().cloned();
                    break;
                }
                "--fake-hook" => o.hook = true,
                "-c" => o.codex_hooks.push(value()),
                "--settings" => o.settings = Some(value().into()),
                // Taken, as Claude Code does; nothing to do with them here.
                "--append-system-prompt-file" | "--mcp-config" => drop(value()),
                "--fake-trust" => o.trust = true,
                "--fake-reply" => o.reply = Some(value()),
                "--fake-work-ms" => o.work = value().parse().ok(),
                "--fake-die-after" => o.die_after = value().parse().ok(),
                "--fake-ask" => o.ask = true,
                "--fake-submit-gate" => o.submit_gate = Some(value().into()),
                "--fake-deaf" => o.deaf = true,
                "--fake-idle-ms" => o.idle = value().parse().ok(),
                "--fake-background-ms" => o.background = value().parse().ok(),
                "--fake-log" => o.log = Some(value().into()),
                // `--dangerously-skip-permissions` and anything else: only logged.
                _ => {}
            }
        }
        o
    }

    pub fn main() -> ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args == ["hook", "codex"] {
            let response =
                vilicus_helper::hook::run_codex_hook(std::io::stdin(), HookEnv::from_env());
            println!("{response}");
            return ExitCode::SUCCESS;
        }
        let mut o = parse(&args);
        if o.hook {
            run_hook(
                std::io::stdin(),
                HookEnv::from_env(),
                Duration::from_secs(1),
            );
            return ExitCode::SUCCESS;
        }
        let log = Log(o.log.clone());
        for arg in &args {
            log.line(&format!("arg: {arg}"));
        }
        let mut hooks = Hooks::load(o.settings.as_deref());
        for cfg in &o.codex_hooks {
            hooks.add_codex_hook(cfg);
        }
        let _console = Console::raw();
        let mut input = Input::start(o.deaf, o.submit_gate.take());
        if o.trust {
            show("Trust this folder? 1 = yes\r\n");
            match input.next(None) {
                Event::Submit(answer) if answer == "1" => show("\r\n"),
                _ => return ExitCode::FAILURE,
            }
        }
        let codex = !o.codex_hooks.is_empty();
        let start = || {
            hooks.run(
                "SessionStart",
                json!({"source": "startup", "model": "fake"}),
            )
        };
        let mut start_on_first_prompt = codex;
        if !codex {
            start();
        }
        show("fake-claude ready\r\n");
        let work = Duration::from_millis(o.work.unwrap_or(200));
        let idle = Duration::from_millis(o.idle.unwrap_or(1000));
        let mut turns = 0;
        // When to tell that the prompt sits idle, after an interrupt.
        let mut idle_at: Option<Instant> = None;
        // When the running background task ends: its notification is the next prompt.
        let mut background_at: Option<Instant> = None;
        loop {
            if o.die_after == Some(turns) {
                return ExitCode::SUCCESS;
            }
            if codex {
                let state = if turns == 0 { "idle" } else { "done" };
                show(&format!("\x1b]7501;state={state}:app=codex\x1b\\"));
            }
            show("> ");
            let prompt = loop {
                if let Some(prompt) = o.initial_prompt.take() {
                    break prompt;
                }
                if background_at.is_some_and(|at| at <= Instant::now()) {
                    background_at = None;
                    break BACKGROUND_NOTIFICATION.to_string();
                }
                let deadline = match (idle_at, background_at) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                match input.next(deadline) {
                    Event::Submit(text) if !text.is_empty() => break text,
                    Event::Submit(_) => {}
                    Event::Esc => log.line("interrupted"),
                    // The background task's turn, at the top of the loop.
                    Event::Timeout if idle_at.is_none_or(|at| at > Instant::now()) => {}
                    Event::Timeout => {
                        idle_at = None;
                        hooks.run(
                            "Notification",
                            json!({"message": "Claude is waiting for your input",
                                   "notification_type": "idle_prompt"}),
                        );
                    }
                    Event::Closed => return ExitCode::SUCCESS,
                }
            };
            idle_at = None;
            if prompt == "/exit" {
                hooks.run("SessionEnd", json!({"reason": "prompt_input_exit"}));
                return ExitCode::SUCCESS;
            }
            if codex {
                show("\x1b]7501;state=working:app=codex\x1b\\");
            }
            if start_on_first_prompt {
                start();
                start_on_first_prompt = false;
            }
            log.line(&format!("prompt: {}", prompt.replace('\n', "⏎")));
            show(&format!("\r\nyou: {}\r\n", prompt.replace('\n', "\r\n")));
            hooks.run("UserPromptSubmit", json!({"prompt": prompt}));
            if o.ask {
                hooks.run(
                    "Notification",
                    json!({"message": "Claude needs your permission to use Bash",
                           "notification_type": "permission_prompt"}),
                );
                show("Allow? y = yes\r\n");
                loop {
                    match input.next(None) {
                        Event::Submit(answer) if answer == "y" => break,
                        Event::Closed => return ExitCode::SUCCESS,
                        _ => {}
                    }
                }
                if codex {
                    hooks.run("PostToolUse", json!({"tool_use_id":"call"}));
                } else {
                    hooks.run(
                        "PostToolBatch",
                        json!({"tool_calls":[{"tool_name":"Bash"}]}),
                    );
                }
            }
            // Working: only Esc counts.
            let done = Instant::now() + work;
            let interrupted = loop {
                match input.next(Some(done)) {
                    Event::Timeout => break false,
                    Event::Esc => break true,
                    Event::Closed => return ExitCode::SUCCESS,
                    Event::Submit(_) => {}
                }
            };
            if interrupted {
                log.line("interrupted");
                show("\r\ninterrupted\r\n");
                idle_at = Some(Instant::now() + idle);
                continue;
            }
            let reply = (o.reply.clone()).unwrap_or_else(|| format!("fake reply to: {prompt}"));
            show(&format!("claude: {reply}\r\n"));
            let background = match o.background.filter(|_| turns == 0) {
                Some(ms) => {
                    background_at = Some(Instant::now() + Duration::from_millis(ms));
                    json!([{"id": BACKGROUND_ID, "type": "shell", "status": "running",
                            "description": "Fake background task", "command": "sleep"}])
                }
                None => json!([]),
            };
            hooks.run(
                "Stop",
                json!({"last_assistant_message": reply, "stop_hook_active": false,
                       "background_tasks": background, "session_crons": []}),
            );
            turns += 1;
        }
    }

    /// `--fake-log`: one line appended per call.
    struct Log(Option<PathBuf>);

    impl Log {
        fn line(&self, line: &str) {
            if let Some(path) = &self.0
                && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    }

    fn show(text: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }

    /// The hooks of the `--settings` file, run like Claude Code runs them.
    struct Hooks {
        /// Per event, each hook's command and arguments.
        commands: HashMap<String, Vec<(String, Vec<String>)>>,
        session: String,
        transcript: String,
        cwd: String,
        turn: std::cell::Cell<u32>,
    }

    impl Hooks {
        fn load(settings: Option<&Path>) -> Hooks {
            let settings: Value = settings
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            let mut commands: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();
            if let Some(events) = settings["hooks"].as_object() {
                for (event, groups) in events {
                    let hooks = (groups.as_array().into_iter().flatten())
                        .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
                        .filter(|hook| hook["type"] == "command")
                        .filter_map(|hook| {
                            let command = hook["command"].as_str()?.to_owned();
                            let args = (hook["args"].as_array().into_iter().flatten())
                                .filter_map(|a| a.as_str().map(str::to_owned))
                                .collect();
                            Some((command, args))
                        });
                    commands.entry(event.clone()).or_default().extend(hooks);
                }
            }
            let session = Uuid::new_v4().to_string();
            let cwd = std::env::current_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_default();
            Hooks {
                commands,
                transcript: format!(r"{cwd}\fake-transcript-{session}.jsonl"),
                session,
                cwd,
                turn: std::cell::Cell::new(0),
            }
        }

        /// Read the actual Codex -c overrides. Run the registered Windows command through
        /// the hook interpreter so tests cover spaced paths and a non-CLI immediate parent.
        fn add_codex_hook(&mut self, cfg: &str) {
            if !cfg.starts_with("hooks.") {
                return;
            }
            let table: toml::Table = toml::from_str(cfg).expect("valid TOML hook config");
            for (event, group) in table["hooks"].as_table().unwrap() {
                let handler = &group[0]["hooks"][0];
                let line = handler["commandWindows"].as_str().unwrap();
                assert_eq!(handler["command"].as_str(), Some(line));
                let args = ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", line]
                    .map(str::to_owned)
                    .into();
                self.commands
                    .insert(event.clone(), vec![("powershell.exe".into(), args)]);
            }
        }

        /// Runs `event`'s hooks, one after another, with `fields` added to the common ones.
        fn run(&self, event: &str, fields: Value) {
            let codex = self.commands.contains_key("Interrupt");
            let event = if codex && event == "Notification" {
                match fields["notification_type"].as_str() {
                    Some("permission_prompt") => "PermissionRequest",
                    _ => "Interrupt",
                }
            } else {
                event
            };
            let Some(commands) = self.commands.get(event) else {
                return;
            };
            let mut json = json!({
                "session_id": self.session,
                "transcript_path": self.transcript,
                "cwd": self.cwd,
                "hook_event_name": event,
            });
            if let (Some(all), Value::Object(own)) = (json.as_object_mut(), fields) {
                all.extend(own);
            }
            if codex {
                if event == "UserPromptSubmit" {
                    self.turn.set(self.turn.get() + 1);
                }
                json["turn_id"] = self.turn.get().to_string().into();
                if event == "PermissionRequest" {
                    json["tool_name"] = "Bash".into();
                    json["tool_use_id"] = "call".into();
                }
            }
            let text = json.to_string();
            for (command, args) in commands {
                let child = Command::new(command)
                    .args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if let Ok(mut child) = child {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let _ = child.wait();
                }
            }
        }
    }

    /// The console in raw mode with virtual-terminal input and bracketed paste, as Claude has
    /// it; put back as it was when dropped.
    struct Console {
        modes: Vec<(windows_sys::Win32::Foundation::HANDLE, CONSOLE_MODE)>,
    }

    impl Console {
        fn raw() -> Console {
            let mut modes = Vec::new();
            for (std, change) in [
                (
                    STD_INPUT_HANDLE,
                    raw_input as fn(CONSOLE_MODE) -> CONSOLE_MODE,
                ),
                (STD_OUTPUT_HANDLE, |mode| {
                    mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                }),
            ] {
                // SAFETY: plain calls on this process's own standard handles.
                unsafe {
                    let handle = GetStdHandle(std);
                    let mut mode = 0;
                    if GetConsoleMode(handle, &mut mode) != 0 {
                        SetConsoleMode(handle, change(mode));
                        modes.push((handle, mode));
                    }
                }
            }
            show("\x1b[?2004h");
            Console { modes }
        }
    }

    fn raw_input(mode: CONSOLE_MODE) -> CONSOLE_MODE {
        (mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
            | ENABLE_VIRTUAL_TERMINAL_INPUT
    }

    impl Drop for Console {
        fn drop(&mut self) {
            show("\x1b[?2004l");
            for (handle, mode) in &self.modes {
                // SAFETY: the handles are this process's standard handles, still open.
                unsafe { SetConsoleMode(*handle, *mode) };
            }
        }
    }

    enum Event {
        /// Enter outside a paste: the line so far.
        Submit(String),
        Esc,
        /// The deadline passed.
        Timeout,
        /// The input ended.
        Closed,
    }

    /// The console's input, read on a thread of its own, as events; what is typed is shown.
    struct Input {
        chunks: Receiver<Vec<u8>>,
        events: VecDeque<Event>,
        /// An escape sequence not complete yet (or a lone Esc).
        pending: String,
        in_paste: bool,
        line: String,
        submit_gate: Option<PathBuf>,
        /// Shows what is typed, but never submits nor interrupts.
        deaf: bool,
    }

    impl Input {
        fn start(deaf: bool, submit_gate: Option<PathBuf>) -> Input {
            let (tx, chunks) = mpsc::channel();
            thread::spawn(move || {
                let mut stdin = std::io::stdin();
                let mut buf = vec![0u8; 4096];
                while let Ok(n @ 1..) = stdin.read(&mut buf) {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
            });
            Input {
                chunks,
                events: VecDeque::new(),
                pending: String::new(),
                in_paste: false,
                line: String::new(),
                submit_gate,
                deaf,
            }
        }

        /// The next event, waiting until `deadline` (for ever without one).
        fn next(&mut self, deadline: Option<Instant>) -> Event {
            loop {
                if let Some(event) = self.events.pop_front() {
                    if self.deaf && matches!(event, Event::Submit(_) | Event::Esc) {
                        continue;
                    }
                    return event;
                }
                let wait = match (self.pending == "\x1b", deadline) {
                    // Wait briefly for the rest of an escape sequence.
                    (true, _) => Some(Instant::now() + ESC_WAIT),
                    (false, deadline) => deadline,
                };
                let chunk = match wait {
                    None => self
                        .chunks
                        .recv()
                        .map_err(|_| RecvTimeoutError::Disconnected),
                    Some(at) => {
                        let left = at.saturating_duration_since(Instant::now());
                        self.chunks.recv_timeout(left)
                    }
                };
                match chunk {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        self.feed(&text);
                    }
                    Err(RecvTimeoutError::Timeout) if self.pending == "\x1b" => {
                        self.pending.clear();
                        self.events.push_back(Event::Esc);
                    }
                    Err(RecvTimeoutError::Timeout) => return Event::Timeout,
                    Err(RecvTimeoutError::Disconnected) => return Event::Closed,
                }
            }
        }

        /// Turns typed text into events and shows it.
        fn feed(&mut self, text: &str) {
            let text = std::mem::take(&mut self.pending) + text;
            let chars: Vec<char> = text.chars().collect();
            let mut echo = String::new();
            let mut i = 0;
            while i < chars.len() {
                let c = chars[i];
                i += 1;
                if c == '\x1b' {
                    match chars.get(i) {
                        // Maybe the start of a sequence: decided by what follows.
                        None => self.pending.push(c),
                        Some('[') => {
                            // CSI: parameters up to a final byte.
                            let end =
                                (i + 1..chars.len()).find(|&j| ('@'..='~').contains(&chars[j]));
                            let Some(end) = end else {
                                self.pending = chars[i - 1..].iter().collect();
                                break;
                            };
                            let sequence: String = chars[i + 1..=end].iter().collect();
                            match sequence.as_str() {
                                "200~" => self.in_paste = true,
                                "201~" => self.in_paste = false,
                                _ => {}
                            }
                            i = end + 1;
                        }
                        Some(_) => self.events.push_back(Event::Esc),
                    }
                    continue;
                }
                match c {
                    '\r' if !self.in_paste => {
                        if self.submit_gate.as_ref().is_none_or(|gate| gate.exists()) {
                            self.events
                                .push_back(Event::Submit(std::mem::take(&mut self.line)));
                        }
                    }
                    // A line break (`\r\n` is one).
                    '\r' | '\n' => {
                        let crlf = c == '\n' && i >= 2 && chars[i - 2] == '\r';
                        if !crlf {
                            self.line.push('\n');
                            echo.push_str("\r\n");
                        }
                    }
                    '\x7f' | '\x08' => {
                        if self.line.pop().is_some() {
                            echo.push_str("\x08 \x08");
                        }
                    }
                    c if c < ' ' => {}
                    c => {
                        self.line.push(c);
                        echo.push(c);
                    }
                }
            }
            show(&echo);
        }
    }
}
