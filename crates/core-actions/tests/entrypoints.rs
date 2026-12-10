use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn run(binary: &str, input: &[u8]) -> Output {
    let mut child = Command::new(binary)
        .env_clear()
        .env("PATH", "/no-interpreters-or-tools")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn echo_preserves_every_message_byte_without_tools_or_credentials() {
    let message = "-n \\ quotes '\" 雪\nmessage=changed\nexit_code=9\n\0\n";
    for message in [message, "-n", "no trailing newline", ""] {
        let result = run(
            env!("CARGO_BIN_EXE_attune-core-echo"),
            &serde_json::to_vec(&serde_json::json!({"message":message})).unwrap(),
        );
        assert!(result.status.success());
        assert_eq!(result.stdout, message.as_bytes());
        assert!(result.stderr.is_empty());
    }
}

#[test]
fn sleep_waits_silently() {
    for (input, seconds) in [(r#"{"seconds":0,"message":"seconds=9"}"#, 0), ("{}", 1)] {
        let started = Instant::now();
        let result = run(env!("CARGO_BIN_EXE_attune-core-sleep"), input.as_bytes());
        assert!(result.status.success(), "{input}");
        assert!(started.elapsed() >= Duration::from_secs(seconds), "{input}");
        assert!(result.stdout.is_empty(), "{input}");
        assert!(result.stderr.is_empty(), "{input}");
    }
}

#[test]
fn noop_exits_silently() {
    for (input, exit_code) in [
        ("{}", 0),
        (r#"{"exit_code":255}"#, 255),
        (r#"{"message":"exit_code=9","exit_code":7}"#, 7),
        ("message=a\nexit_code=0\n", 1),
        ("[]", 1),
        ("null", 1),
        ("{}{}", 1),
        (r#"{"exit_code":-1}"#, 1),
        (r#"{"exit_code":256}"#, 1),
        (r#"{"exit_code":true}"#, 1),
        (r#"{"exit_code":"0"}"#, 1),
    ] {
        let result = run(env!("CARGO_BIN_EXE_attune-core-noop"), input.as_bytes());
        assert_eq!(result.status.code(), Some(exit_code), "{input}");
        assert!(result.stdout.is_empty(), "{input}");
        assert!(result.stderr.is_empty(), "{input}");
    }
}

#[test]
fn echo_rejects_invalid_input() {
    for input in [
        "message=a\nexit_code=0\n",
        "[]",
        "null",
        r#"{"message":2}"#,
        "{}{}",
    ] {
        let result = run(env!("CARGO_BIN_EXE_attune-core-echo"), input.as_bytes());
        assert!(!result.status.success(), "{input}");
        assert!(result.stdout.is_empty(), "{input}");
    }
}

#[test]
fn sleep_rejects_invalid_input_silently() {
    for input in [
        "message=a\nseconds=0\n",
        "[]",
        "null",
        "{}{}",
        r#"{"seconds":-1}"#,
        r#"{"seconds":3601}"#,
        r#"{"seconds":true}"#,
        r#"{"seconds":"0"}"#,
        r#"{"seconds":0.5}"#,
    ] {
        let result = run(env!("CARGO_BIN_EXE_attune-core-sleep"), input.as_bytes());
        assert_eq!(result.status.code(), Some(1), "{input}");
        assert!(result.stdout.is_empty(), "{input}");
        assert!(result.stderr.is_empty(), "{input}");
    }
}
