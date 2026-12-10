use std::io::Write;
use std::process::{Command, Output, Stdio};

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
fn message_cannot_replace_sleep_duration() {
    let message = "雪\nexit_code=9\nseconds=3600\n";
    let input = serde_json::json!({"message":message,"seconds":0});
    let result = run(
        env!("CARGO_BIN_EXE_attune-core-sleep"),
        &serde_json::to_vec(&input).unwrap(),
    );
    assert!(result.status.success());
    assert_eq!(
        result.stdout,
        format!("{message}\nSlept for 0 seconds\n").as_bytes()
    );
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
fn invalid_values_and_old_physical_lines_fail_closed() {
    for binary in [
        env!("CARGO_BIN_EXE_attune-core-echo"),
        env!("CARGO_BIN_EXE_attune-core-sleep"),
    ] {
        for input in [
            "message=a\nexit_code=0\n",
            "[]",
            "null",
            "{\"message\":2}",
            "{}{}",
        ] {
            let result = run(binary, input.as_bytes());
            assert!(!result.status.success(), "{binary}: {input}");
            assert!(result.stdout.is_empty());
        }
    }
    for seconds in ["-1", "3601", "true", r#""0""#, "0.5"] {
        let input = format!(r#"{{"seconds":{seconds}}}"#);
        let result = run(env!("CARGO_BIN_EXE_attune-core-sleep"), input.as_bytes());
        assert!(!result.status.success(), "{input}");
    }
}
