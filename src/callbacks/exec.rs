use miniserde::{Deserialize, Serialize, json};
use std::process::Stdio;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::process::Command;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RemoteExec {
    task_id: String,
    command: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RemoteExecCallback {
    task_id: String,
    result: String,
    exit_code: i32,
    finished_at: String,
}

// Receive string directly instead of struct to avoid redundant parsing
pub async fn exec_command(
    utf8_str: &str,
    callback_url: String,
    ignore_unsafe_cert: &bool,
) -> Result<(), String> {
    let remote_exec: RemoteExec =
        json::from_str(utf8_str).map_err(|_| "Failed to parse RemoteExec".to_string())?;

    let exec = tokio::spawn(async move {
        #[cfg(windows)]
        let mut process = {
            let mut process = Command::new("bash");
            process.arg("-c").arg(&remote_exec.command);
            process
        };
        #[cfg(not(windows))]
        let mut process = {
            let shell = if std::path::Path::new("/bin/bash").exists() {
                "bash"
            } else {
                "sh"
            };
            let mut process = Command::new(shell);
            process.arg("-c").arg(&remote_exec.command);
            process
        };
        process.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = match process.spawn() {
            Ok(child) => child,
            Err(e) => return (-1, format!("failed to execute process: {e}")),
        };

        let output = match child.wait_with_output().await {
            Ok(output) => output,
            Err(e) => return (-1, format!("failed to get process output: {e}")),
        };

        let stdout_str = String::from_utf8_lossy(&output.stdout);
        let stderr_str = String::from_utf8_lossy(&output.stderr);

        let status = output.status.code().unwrap_or(1);

        (status, format!("{stdout_str}{stderr_str}"))
    });

    let (status, output) = match exec.await {
        Ok(result) => result,
        Err(e) => (-1, format!("failed to join process task: {e}")),
    };

    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let finished_at = now.format(&Rfc3339).unwrap_or_default();

    let reply = RemoteExecCallback {
        task_id: remote_exec.task_id,
        result: output,
        exit_code: status,
        finished_at,
    };

    let params = json::to_string(&reply);
    let json_string =
        crate::protocol::notification(crate::protocol::METHOD_AGENT_TASK_RESULT, &params);
    #[cfg(feature = "ureq-support")]
    {
        use crate::utils::create_ureq_agent;
        let agent = create_ureq_agent(*ignore_unsafe_cert);
        if let Ok(req) = agent
            .post(callback_url)
            .header("Content-Type", "application/json")
            .send(&json_string)
        {
            if req.status().is_success() {
                Ok(())
            } else {
                Err("server returned a error".to_string())
            }
        } else {
            Err("Unable to connect server".to_string())
        }
    }

    #[cfg(feature = "nyquest-support")]
    {
        use nyquest::Body;
        use nyquest::Request;
        let client = crate::utils::create_nyquest_client(*ignore_unsafe_cert);
        let body = Body::text(json_string, "application/json");
        let request = Request::post(callback_url).with_body(body);

        if let Ok(res) = client.request(request) {
            if res.status().is_successful() {
                Ok(())
            } else {
                Err("server returned a error".to_string())
            }
        } else {
            Err("Unable to connect server".to_string())
        }
    }
}
