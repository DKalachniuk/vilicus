//! A scripted stand-in for `claude`, for recording the README's demo (docs/screenshots.md). No AI
//! and no network: it prints a fixed scene and runs the hooks of the `--settings` file, so
//! Vilicus shows the real working, waiting and done states. Never shipped.
//!
//! `--demo checkout` works, asks a question and goes on after the answer; `--demo login`
//! finishes quickly; anything else keeps working for a minute.

#[cfg(windows)]
fn main() {
    demo::main()
}

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
mod demo {
    use std::{
        io::{Read, Write},
        process::{Command, Stdio},
        thread::sleep,
        time::Duration,
    };

    use serde_json::{Value, json};
    use vilicus_protocol::Uuid;
    use windows_sys::Win32::System::Console::{
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        ENABLE_WRAP_AT_EOL_OUTPUT, GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleMode, SetConsoleOutputCP,
    };

    const DIM: &str = "\x1b[38;5;245m";
    const VIOLET: &str = "\x1b[38;5;141m";
    const GREEN: &str = "\x1b[38;5;114m";
    const AMBER: &str = "\x1b[38;5;221m";
    const RESET: &str = "\x1b[0m";

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        let after = |name: &str| {
            let at = args.iter().position(|a| a == name)?;
            args.get(at + 1).cloned()
        };
        let agent = Agent {
            hooks: after("--settings")
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default(),
            session: Uuid::new_v4().to_string(),
        };
        raw_console();
        show(&format!(
            "{VIOLET}Demo agent{RESET} {DIM}· scripted for this recording, no AI{RESET}\r\n\r\n"
        ));
        agent.hook("SessionStart", json!({"source": "startup"}));
        let scene = after("--demo").unwrap_or_default();
        while let Some(prompt) = read_line() {
            show(&format!("{VIOLET}>{RESET} {prompt}\r\n\r\n"));
            agent.hook("UserPromptSubmit", json!({"prompt": prompt}));
            agent.play(&scene);
            agent.hook(
                "Stop",
                json!({"last_assistant_message": "Done.", "stop_hook_active": false,
                       "background_tasks": [], "session_crons": []}),
            );
        }
    }

    struct Agent {
        hooks: Value,
        session: String,
    }

    impl Agent {
        fn play(&self, scene: &str) {
            match scene {
                "checkout" => {
                    step("Reading src/checkout/payment.ts", 1400);
                    step("Found it: a retry sends the payment twice", 1400);
                    step("Added an idempotency key to each payment", 1400);
                    step("Tests pass", 900);
                    show(&format!(
                        "\r\n{AMBER}? Deploy the fix to staging?{RESET} {DIM}yes / no{RESET}\r\n\r\n"
                    ));
                    self.hook(
                        "Notification",
                        json!({"message": "Deploy the fix to staging?",
                               "notification_type": "permission_prompt"}),
                    );
                    let answer = read_line().unwrap_or_default();
                    show(&format!("{VIOLET}>{RESET} {answer}\r\n\r\n"));
                    self.hook(
                        "PostToolBatch",
                        json!({"tool_calls": [{"tool_name": "Bash"}]}),
                    );
                    if answer.trim().eq_ignore_ascii_case("yes") {
                        step("Deploying to staging", 1800);
                        step("Checkout works on staging", 1200);
                        done("The fix is on staging.");
                    } else {
                        done("Not deployed.");
                    }
                }
                "login" => {
                    step("Updated the login screen", 300);
                    done("Ready for review.");
                }
                _ => {
                    for n in 1..=40 {
                        step(&format!("Reading merged pull request {n} of 40"), 1500);
                    }
                    done("Release notes drafted.");
                }
            }
        }

        /// Runs `event`'s hooks as Claude Code does: the event's JSON on their stdin.
        fn hook(&self, event: &str, mut fields: Value) {
            fields["session_id"] = self.session.clone().into();
            fields["transcript_path"] = "demo.jsonl".into();
            fields["cwd"] = ".".into();
            fields["hook_event_name"] = event.into();
            let groups = self.hooks["hooks"][event].as_array();
            for hook in (groups.into_iter().flatten())
                .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            {
                let args = hook["args"].as_array().into_iter().flatten();
                let child = Command::new(hook["command"].as_str().unwrap_or_default())
                    .args(args.filter_map(Value::as_str))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if let Ok(mut child) = child {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(fields.to_string().as_bytes());
                    }
                    let _ = child.wait();
                }
            }
        }
    }

    fn step(text: &str, ms: u64) {
        show(&format!("{VIOLET}●{RESET} {text}\r\n"));
        sleep(Duration::from_millis(ms));
    }

    fn done(text: &str) {
        show(&format!(
            "\r\n{GREEN}✓ Done.{RESET} {text}\r\n\r\n{VIOLET}>{RESET} "
        ));
    }

    fn show(text: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }

    /// The next submitted line; bracketed-paste markers and other escape sequences are dropped.
    fn read_line() -> Option<String> {
        let mut line = Vec::new();
        let mut escape = false;
        for byte in std::io::stdin().lock().bytes() {
            match byte.ok()? {
                0x1b => escape = true,
                b if escape => escape = !(b.is_ascii_alphabetic() || b == b'~'),
                b'\r' | b'\n' if line.is_empty() => {}
                b'\r' | b'\n' => return String::from_utf8(line).ok(),
                0x08 | 0x7f => drop(line.pop()),
                b => line.push(b),
            }
        }
        None
    }

    /// Raw input, and UTF-8 output with colours.
    fn raw_console() {
        // SAFETY: plain Win32 calls on this process's own console handles.
        unsafe {
            SetConsoleOutputCP(65001);
            SetConsoleMode(
                GetStdHandle(STD_INPUT_HANDLE),
                ENABLE_VIRTUAL_TERMINAL_INPUT,
            );
            SetConsoleMode(
                GetStdHandle(STD_OUTPUT_HANDLE),
                ENABLE_PROCESSED_OUTPUT
                    | ENABLE_WRAP_AT_EOL_OUTPUT
                    | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            );
        }
        // The title, and bracketed paste as Claude Code asks for it.
        show("\x1b]0;Demo agent\x07\x1b[?2004h");
    }
}
