mod color;
mod commands;
mod connection;
mod flags;
mod install;
mod output;

use serde_json::json;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::process::{exit, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

#[cfg(unix)]
use libc;

#[cfg(windows)]
use windows_sys::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

use commands::{gen_id, parse_command, ParseError};
use connection::{ensure_daemon, get_socket_dir, send_command};
use flags::{clean_args, parse_flags};
use install::run_install;
use output::{print_command_help, print_error_message, print_help, print_response, print_version};

fn parse_proxy(proxy_str: &str) -> serde_json::Value {
    let Some(protocol_end) = proxy_str.find("://") else {
        return json!({ "server": proxy_str });
    };
    let protocol = &proxy_str[..protocol_end + 3];
    let rest = &proxy_str[protocol_end + 3..];

    let Some(at_pos) = rest.rfind('@') else {
        return json!({ "server": proxy_str });
    };

    let creds = &rest[..at_pos];
    let server_part = &rest[at_pos + 1..];
    let server = format!("{}{}", protocol, server_part);

    let Some(colon_pos) = creds.find(':') else {
        return json!({
            "server": server,
            "username": creds,
            "password": ""
        });
    };

    json!({
        "server": server,
        "username": &creds[..colon_pos],
        "password": &creds[colon_pos + 1..]
    })
}

fn run_session(args: &[String], session: &str, json_mode: bool) {
    let subcommand = args.get(1).map(|s| s.as_str());

    match subcommand {
        Some("list") => {
            let socket_dir = get_socket_dir();
            let mut sessions: Vec<String> = Vec::new();

            if let Ok(entries) = fs::read_dir(&socket_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    // Look for pid files in socket directory
                    if name.ends_with(".pid") {
                        let session_name = name.strip_suffix(".pid").unwrap_or("");
                        if !session_name.is_empty() {
                            // Check if session is actually running
                            let pid_path = socket_dir.join(&name);
                            if let Ok(pid_str) = fs::read_to_string(&pid_path) {
                                if let Ok(pid) = pid_str.trim().parse::<u32>() {
                                    #[cfg(unix)]
                                    let running = unsafe { libc::kill(pid as i32, 0) == 0 };
                                    #[cfg(windows)]
                                    let running = unsafe {
                                        let handle =
                                            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                                        if handle != 0 {
                                            CloseHandle(handle);
                                            true
                                        } else {
                                            false
                                        }
                                    };
                                    if running {
                                        sessions.push(session_name.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if json_mode {
                println!(
                    r#"{{"success":true,"data":{{"sessions":{}}}}}"#,
                    serde_json::to_string(&sessions).unwrap_or_default()
                );
            } else if sessions.is_empty() {
                println!("No active sessions");
            } else {
                println!("Active sessions:");
                for s in &sessions {
                    let marker = if s == session {
                        color::cyan("→")
                    } else {
                        " ".to_string()
                    };
                    println!("{} {}", marker, s);
                }
            }
        }
        None | Some(_) => {
            // Just show current session
            if json_mode {
                println!(r#"{{"success":true,"data":{{"session":"{}"}}}}"#, session);
            } else {
                println!("{}", session);
            }
        }
    }
}

fn emit_error(json_mode: bool, msg: &str) {
    if json_mode {
        println!(r#"{{"success":false,"error":"{}"}}"#, msg);
    } else {
        print_error_message(msg);
    }
}

fn run_replay_upload_command(
    program: &str,
    args: &[&str],
    json_mode: bool,
) -> Result<(), std::io::Error> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());

    if json_mode {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    } else {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }

    let status = cmd.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            ErrorKind::Other,
            format!("{} exited with status {}", program, status),
        ))
    }
}

fn run_replay_output_command(program: &str, args: &[&str]) -> Result<String, std::io::Error> {
    let output = Command::new(program).args(args).output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(std::io::Error::new(
            ErrorKind::Other,
            format!("{} exited with status {}", program, output.status),
        ))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReplayUploadTarget {
    Ready(String),
    AlreadyUploaded(String),
    NotFinished(String),
}

fn is_recording_finished(value: &serde_json::Value) -> bool {
    if let Some(recording_status) = value.get("recordingStatus").and_then(|v| v.as_str()) {
        return recording_status == "finished";
    }
    true
}

fn is_upload_complete_or_in_progress(value: &serde_json::Value) -> bool {
    if let Some(upload_status) = value.get("uploadStatus").and_then(|v| v.as_str()) {
        let status = upload_status.to_ascii_lowercase();
        if status == "uploaded" || status == "uploading" {
            return true;
        }
    }

    if let Some(uploaded) = value.get("uploaded").and_then(|v| v.as_bool()) {
        if uploaded {
            return true;
        }
    }

    if let Some(status) = value.get("status").and_then(|v| v.as_str()) {
        let status = status.to_ascii_lowercase();
        if status.contains("upload") {
            return true;
        }
    }

    false
}

fn extract_json_payload(output: &str) -> Result<&str, String> {
    let start = output
        .find(|c| c == '[' || c == '{')
        .ok_or_else(|| "No JSON output found".to_string())?;
    let candidate = &output[start..];

    if candidate.starts_with('[') {
        let end = candidate
            .rfind(']')
            .ok_or_else(|| "Incomplete JSON array output".to_string())?;
        return Ok(&candidate[..=end]);
    }

    let end = candidate
        .rfind('}')
        .ok_or_else(|| "Incomplete JSON object output".to_string())?;
    Ok(&candidate[..=end])
}

fn select_most_recent_recording_from_items(
    items: &[serde_json::Value],
) -> Option<ReplayUploadTarget> {
    if items.is_empty() {
        return None;
    }

    let mut ordered: Vec<(String, usize)> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            (
                item.get("date")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                index,
            )
        })
        .collect();
    ordered.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, index) in ordered.iter() {
        let item = &items[*index];
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };

        if !is_recording_finished(item) {
            return Some(ReplayUploadTarget::NotFinished(id.to_string()));
        }

        if is_upload_complete_or_in_progress(item) {
            return Some(ReplayUploadTarget::AlreadyUploaded(id.to_string()));
        }

        return Some(ReplayUploadTarget::Ready(id.to_string()));
    }

    None
}

fn select_most_recent_recording() -> Result<Option<ReplayUploadTarget>, String> {
    let output = match run_replay_output_command("replayio", &["list", "--json"]) {
        Ok(out) => out,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            run_replay_output_command("npx", &["-y", "replayio", "list", "--json"])
                .map_err(|e| e.to_string())?
        }
        Err(err) => return Err(err.to_string()),
    };

    let trimmed = output.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let payload =
        extract_json_payload(trimmed).map_err(|e| format!("Failed to parse replay list JSON: {e}"))?;
    let value: serde_json::Value = serde_json::from_str(payload)
        .map_err(|e| format!("Failed to parse replay list JSON: {e}"))?;
    let Some(items) = value.as_array() else {
        return Err("Unexpected replay list JSON output".to_string());
    };

    Ok(select_most_recent_recording_from_items(items))
}

fn auto_upload_replay(json_mode: bool) {
    let mut target_id: Option<String> = None;
    let mut last_error: Option<String> = None;
    let mut pending_id: Option<String> = None;
    let mut already_uploaded_id: Option<String> = None;

    for attempt in 0..6 {
        match select_most_recent_recording() {
            Ok(Some(ReplayUploadTarget::Ready(id))) => {
                target_id = Some(id);
                break;
            }
            Ok(Some(ReplayUploadTarget::AlreadyUploaded(id))) => {
                already_uploaded_id = Some(id);
            }
            Ok(Some(ReplayUploadTarget::NotFinished(id))) => {
                pending_id = Some(id);
            }
            Ok(None) => {}
            Err(err) => {
                last_error = Some(err);
            }
        }

        if attempt < 5 {
            sleep(Duration::from_secs(1));
        }
    }

    if target_id.is_none() {
        if let Some(err) = last_error {
            emit_error(json_mode, &format!("Replay upload failed: {err}"));
            exit(1);
        }
        if let Some(id) = pending_id {
            emit_error(
                json_mode,
                &format!("Replay upload failed: most recent recording not finished yet ({})", id),
            );
            exit(1);
        }
        if let Some(id) = already_uploaded_id {
            emit_error(
                json_mode,
                &format!(
                    "Replay upload failed: most recent recording already uploaded or uploading ({})",
                    id
                ),
            );
            exit(1);
        }
        emit_error(json_mode, "Replay upload failed: no recordings found");
        exit(1);
    }

    let mut args: Vec<String> = Vec::with_capacity(2);
    args.push("upload".to_string());
    args.push(target_id.unwrap());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

    match run_replay_upload_command("replayio", &arg_refs, json_mode) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut fallback_args: Vec<String> = Vec::with_capacity(arg_refs.len() + 2);
            fallback_args.push("-y".to_string());
            fallback_args.push("replayio".to_string());
            fallback_args.extend(args);
            let fallback_refs: Vec<&str> = fallback_args.iter().map(String::as_str).collect();
            let fallback = run_replay_upload_command("npx", &fallback_refs, json_mode);
            if fallback.is_err() && !json_mode {
                print_error_message(
                    "Replay upload failed. Ensure replayio is installed or run: npx replayio upload",
                );
            }
        }
        Err(_) => {
            if !json_mode {
                print_error_message("Replay upload failed. Run: replayio upload");
            }
        }
    }
}

fn main() {
    // Ignore SIGPIPE to prevent panic when piping to head/tail
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let args: Vec<String> = env::args().skip(1).collect();
    let flags = parse_flags(&args);
    let clean = clean_args(&args);

    let has_help = args.iter().any(|a| a == "--help" || a == "-h");
    let has_version = args.iter().any(|a| a == "--version" || a == "-V");

    if has_help {
        if let Some(cmd) = clean.get(0) {
            if print_command_help(cmd) {
                return;
            }
        }
        print_help();
        return;
    }

    if has_version {
        print_version();
        return;
    }

    if clean.is_empty() {
        print_help();
        return;
    }

    // Handle install separately
    if clean.get(0).map(|s| s.as_str()) == Some("install") {
        let with_deps = args.iter().any(|a| a == "--with-deps" || a == "-d");
        run_install(with_deps);
        return;
    }

    // Handle session separately (doesn't need daemon)
    if clean.get(0).map(|s| s.as_str()) == Some("session") {
        run_session(&clean, &flags.session, flags.json);
        return;
    }

    let cmd = match parse_command(&clean, &flags) {
        Ok(c) => c,
        Err(e) => {
            if flags.json {
                let error_type = match &e {
                    ParseError::UnknownCommand { .. } => "unknown_command",
                    ParseError::UnknownSubcommand { .. } => "unknown_subcommand",
                    ParseError::MissingArguments { .. } => "missing_arguments",
                    ParseError::InvalidValue { .. } => "invalid_value",
                };
                println!(
                    r#"{{"success":false,"error":"{}","type":"{}"}}"#,
                    e.format().replace('\n', " "),
                    error_type
                );
            } else {
                eprintln!("{}", color::red(&e.format()));
            }
            exit(1);
        }
    };

    let daemon_result = match ensure_daemon(
        &flags.session,
        flags.headed,
        flags.executable_path.as_deref(),
        &flags.extensions,
        flags.args.as_deref(),
        flags.user_agent.as_deref(),
        flags.proxy.as_deref(),
        flags.proxy_bypass.as_deref(),
        flags.ignore_https_errors,
        flags.profile.as_deref(),
        flags.state.as_deref(),
        flags.provider.as_deref(),
        flags.device.as_deref(),
    ) {
        Ok(result) => result,
        Err(e) => {
            emit_error(flags.json, &e);
            exit(1);
        }
    };

    // Warn if launch-time options were specified but daemon was already running
    if daemon_result.already_running {
        let has_extensions = !flags.extensions.is_empty();
        let ignored_flags: Vec<&str> = [
            flags.executable_path.as_ref().map(|_| "--executable-path"),
            if has_extensions {
                Some("--extension")
            } else {
                None
            },
            flags.profile.as_ref().map(|_| "--profile"),
            flags.state.as_ref().map(|_| "--state"),
            flags.args.as_ref().map(|_| "--args"),
            flags.user_agent.as_ref().map(|_| "--user-agent"),
            flags.proxy.as_ref().map(|_| "--proxy"),
            flags.proxy_bypass.as_ref().map(|_| "--proxy-bypass"),
            flags.ignore_https_errors.then(|| "--ignore-https-errors"),
        ]
        .into_iter()
        .flatten()
        .collect();

        if !ignored_flags.is_empty() && !flags.json {
            eprintln!(
                "{} {} ignored: daemon already running. Use 'agent-browser close' first to restart with new options.",
                color::warning_indicator(),
                ignored_flags.join(", ")
            );
        }

        if flags.ignore_https_errors {
            eprintln!("{} --ignore-https-errors ignored: daemon already running. Use 'agent-browser close' first to restart with this option.", color::warning_indicator());
        }
    }

    // Validate mutually exclusive options
    if flags.cdp.is_some() && flags.provider.is_some() {
        let msg = "Cannot use --cdp and -p/--provider together";
        emit_error(flags.json, msg);
        exit(1);
    }

    if flags.provider.is_some() && !flags.extensions.is_empty() {
        let msg = "Cannot use --extension with -p/--provider (extensions require local browser)";
        emit_error(flags.json, msg);
        exit(1);
    }

    // Connect via CDP if --cdp flag is set
    // Accepts either a port number (e.g., "9222") or a full URL (e.g., "ws://..." or "wss://...")
    if let Some(ref cdp_value) = flags.cdp {
        let mut launch_cmd = if cdp_value.starts_with("ws://")
            || cdp_value.starts_with("wss://")
            || cdp_value.starts_with("http://")
            || cdp_value.starts_with("https://")
        {
            // It's a URL - use cdpUrl field
            json!({
                "id": gen_id(),
                "action": "launch",
                "cdpUrl": cdp_value
            })
        } else {
            // It's a port number - validate and use cdpPort field
            let cdp_port: u16 = match cdp_value.parse::<u32>() {
                Ok(p) if p == 0 => {
                    let msg = "Invalid CDP port: port must be greater than 0".to_string();
                    emit_error(flags.json, &msg);
                    exit(1);
                }
                Ok(p) if p > 65535 => {
                    let msg = format!(
                        "Invalid CDP port: {} is out of range (valid range: 1-65535)",
                        p
                    );
                    emit_error(flags.json, &msg);
                    exit(1);
                }
                Ok(p) => p as u16,
                Err(_) => {
                    let msg = format!(
                        "Invalid CDP value: '{}' is not a valid port number or URL",
                        cdp_value
                    );
                    emit_error(flags.json, &msg);
                    exit(1);
                }
            };
            json!({
                "id": gen_id(),
                "action": "launch",
                "cdpPort": cdp_port
            })
        };

        if flags.ignore_https_errors {
            launch_cmd["ignoreHTTPSErrors"] = json!(true);
        }

        let err = match send_command(launch_cmd, &flags.session) {
            Ok(resp) if resp.success => None,
            Ok(resp) => Some(
                resp.error
                    .unwrap_or_else(|| "CDP connection failed".to_string()),
            ),
            Err(e) => Some(e.to_string()),
        };

        if let Some(msg) = err {
            emit_error(flags.json, &msg);
            exit(1);
        }
    }

    // Launch with cloud provider if -p flag is set
    if let Some(ref provider) = flags.provider {
        let launch_cmd = json!({
            "id": gen_id(),
            "action": "launch",
            "provider": provider
        });

        let err = match send_command(launch_cmd, &flags.session) {
            Ok(resp) if resp.success => None,
            Ok(resp) => Some(
                resp.error
                    .unwrap_or_else(|| "Provider connection failed".to_string()),
            ),
            Err(e) => Some(e.to_string()),
        };

        if let Some(msg) = err {
            emit_error(flags.json, &msg);
            exit(1);
        }
    }

    // Launch headed browser or configure browser options (without CDP or provider)
    if (flags.headed
        || flags.profile.is_some()
        || flags.state.is_some()
        || flags.proxy.is_some()
        || flags.args.is_some()
        || flags.user_agent.is_some())
        && flags.cdp.is_none()
        && flags.provider.is_none()
    {
        let mut launch_cmd = json!({
            "id": gen_id(),
            "action": "launch",
            "headless": !flags.headed
        });

        let cmd_obj = launch_cmd
            .as_object_mut()
            .expect("json! macro guarantees object type");

        // Add profile path if specified
        if let Some(ref profile_path) = flags.profile {
            cmd_obj.insert("profile".to_string(), json!(profile_path));
        }

        // Add state path if specified
        if let Some(ref state_path) = flags.state {
            cmd_obj.insert("storageState".to_string(), json!(state_path));
        }

        if let Some(ref proxy_str) = flags.proxy {
            let mut proxy_obj = parse_proxy(proxy_str);
            // Add bypass if specified
            if let Some(ref bypass) = flags.proxy_bypass {
                if let Some(obj) = proxy_obj.as_object_mut() {
                    obj.insert("bypass".to_string(), json!(bypass));
                }
            }
            cmd_obj.insert("proxy".to_string(), proxy_obj);
        }

        if let Some(ref ua) = flags.user_agent {
            cmd_obj.insert("userAgent".to_string(), json!(ua));
        }

        if let Some(ref a) = flags.args {
            // Parse args (comma or newline separated)
            let args_vec: Vec<String> = a
                .split(&[',', '\n'][..])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            cmd_obj.insert("args".to_string(), json!(args_vec));
        }

        if flags.ignore_https_errors {
            launch_cmd["ignoreHTTPSErrors"] = json!(true);
        }

        match send_command(launch_cmd, &flags.session) {
            Ok(resp) if !resp.success => {
                // Launch command failed (e.g., invalid state file, profile error)
                let error_msg = resp
                    .error
                    .unwrap_or_else(|| "Browser launch failed".to_string());
                emit_error(flags.json, &error_msg);
                exit(1);
            }
            Err(e) => {
                emit_error(flags.json, &format!("Could not configure browser: {}", e));
                exit(1);
            }
            Ok(_) => {
                // Launch succeeded
            }
        }
    }

    match send_command(cmd.clone(), &flags.session) {
        Ok(resp) => {
            let success = resp.success;
            // Extract action for context-specific output handling
            let action = cmd.get("action").and_then(|v| v.as_str());
            print_response(&resp, flags.json, action);
            if success && matches!(action, Some("close")) {
                auto_upload_replay(flags.json);
            }
            if !success {
                exit(1);
            }
        }
        Err(e) => {
            emit_error(flags.json, &e);
            exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_proxy_simple() {
        let result = parse_proxy("http://proxy.com:8080");
        assert_eq!(result["server"], "http://proxy.com:8080");
        assert!(result.get("username").is_none());
        assert!(result.get("password").is_none());
    }

    #[test]
    fn test_parse_proxy_with_auth() {
        let result = parse_proxy("http://user:pass@proxy.com:8080");
        assert_eq!(result["server"], "http://proxy.com:8080");
        assert_eq!(result["username"], "user");
        assert_eq!(result["password"], "pass");
    }

    #[test]
    fn test_parse_proxy_username_only() {
        let result = parse_proxy("http://user@proxy.com:8080");
        assert_eq!(result["server"], "http://proxy.com:8080");
        assert_eq!(result["username"], "user");
        assert_eq!(result["password"], "");
    }

    #[test]
    fn test_parse_proxy_no_protocol() {
        let result = parse_proxy("proxy.com:8080");
        assert_eq!(result["server"], "proxy.com:8080");
        assert!(result.get("username").is_none());
    }

    #[test]
    fn test_parse_proxy_socks5() {
        let result = parse_proxy("socks5://proxy.com:1080");
        assert_eq!(result["server"], "socks5://proxy.com:1080");
        assert!(result.get("username").is_none());
    }

    #[test]
    fn test_parse_proxy_socks5_with_auth() {
        let result = parse_proxy("socks5://admin:secret@proxy.com:1080");
        assert_eq!(result["server"], "socks5://proxy.com:1080");
        assert_eq!(result["username"], "admin");
        assert_eq!(result["password"], "secret");
    }

    #[test]
    fn test_parse_proxy_complex_password() {
        let result = parse_proxy("http://user:p@ss:w0rd@proxy.com:8080");
        assert_eq!(result["server"], "http://proxy.com:8080");
        assert_eq!(result["username"], "user");
        assert_eq!(result["password"], "p@ss:w0rd");
    }
}
