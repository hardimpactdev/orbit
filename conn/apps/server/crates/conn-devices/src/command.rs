//! The command `device_open` returns: `conn-server device-command <server> <id> <action>`.
//!
//! It turns its arguments into one typed action and sends it to this machine's Conn Server. The
//! calling agent session's credential comes from the environment, so the command line, which
//! activity records, holds no secret: the ID alone opens nothing. The server decides everything
//! else, so there is no option for a device, a Mac or a session, and nothing is installed or
//! stored for it.

use std::time::Duration;

use conn_hub_api::contract::device_relay::{Action, Button};
use serde_json::{Value, json};

use crate::http;

pub const SUBCOMMAND: &str = "device-command";
/// Where Conn Server takes the command's actions.
pub const PATH: &str = "/api/device-command";
/// Above the server's own wait for the Mac.
const TIMEOUT: Duration = Duration::from_secs(120);

/// What an ended command answers.
pub const ENDED: &str = "This device command has ended: its device was closed or opened again, access was turned off, or the agent session that opened it is over. Call device_open again if you still need the device.";

/// What a caller without a live agent session's credential gets.
pub const UNAUTHENTICATED: &str = "This shell belongs to no live agent session with device access. Run the command from the agent session that opened the device, or call device_open again.";

pub(crate) const USAGE: &str = "Actions:
  launch <bundle-or-package-id>
  tap <x> <y>
  swipe <from-x> <from-y> <to-x> <to-y> [duration-ms]
  text <text>
  button home|back|lock
Coordinates are pixels of device_screenshot. The command is bound to one device and takes no options.";

/// Reads the arguments after the ID.
pub fn parse_action(args: &[String]) -> Result<Action, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let number = |word: &str| {
        word.parse::<u32>()
            .map_err(|_| format!("Not a whole number of zero or more: {word}\n{USAGE}"))
    };
    match words.as_slice() {
        ["launch", app_id] => Ok(Action::Launch {
            app_id: (*app_id).to_owned(),
        }),
        ["tap", x, y] => Ok(Action::Tap {
            x: number(x)?,
            y: number(y)?,
        }),
        ["swipe", from_x, from_y, to_x, to_y, rest @ ..] if rest.len() < 2 => Ok(Action::Swipe {
            from_x: number(from_x)?,
            from_y: number(from_y)?,
            to_x: number(to_x)?,
            to_y: number(to_y)?,
            duration_ms: rest.first().map_or(Ok(300), |ms| number(ms))?,
        }),
        ["text", text] => Ok(Action::Text {
            text: (*text).to_owned(),
        }),
        ["button", "home"] => Ok(Action::Button {
            button: Button::Home,
        }),
        ["button", "back"] => Ok(Action::Button {
            button: Button::Back,
        }),
        ["button", "lock"] => Ok(Action::Button {
            button: Button::Lock,
        }),
        _ => Err(USAGE.to_owned()),
    }
}

/// Runs the command with the arguments after [`SUBCOMMAND`] and the credential from the
/// environment, and returns its exit code.
pub fn main(args: &[String], credential: Option<&str>) -> i32 {
    match run(args, credential) {
        Ok(()) => {
            println!("done");
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

fn run(args: &[String], credential: Option<&str>) -> Result<(), String> {
    let [server, id, action @ ..] = args else {
        return Err("Run the command device_open returned, as it is.".into());
    };
    let action = parse_action(action)?;
    let credential = credential.ok_or(UNAUTHENTICATED)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "The command could not start.")?;
    let answer = runtime
        .block_on(http::fetch(
            "POST",
            &format!("{server}{PATH}"),
            &[("authorization", &format!("Bearer {credential}"))],
            Some(&json!({ "command": id, "action": action })),
            TIMEOUT,
            http::MAX_JSON_BYTES,
        ))
        .map_err(|_| "Conn Server did not answer. If this shell runs in a network sandbox, run the command with network access. Otherwise look at the screen before you repeat the action.")?;
    if answer.status == 200 {
        return Ok(());
    }
    let body: Value = serde_json::from_slice(&answer.body).unwrap_or_default();
    Err(body["message"]
        .as_str()
        .unwrap_or("Conn Server refused the action.")
        .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Option<Value> {
        let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
        serde_json::to_value(parse_action(&args).ok()?).ok()
    }

    #[test]
    fn device_command_takes_typed_actions_and_no_options() {
        for (line, action) in [
            ("tap 1 2", json!({"type": "tap", "x": 1, "y": 2})),
            (
                "swipe 1 2 3 4",
                json!({"type": "swipe", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "duration_ms": 300}),
            ),
            ("text --udid", json!({"type": "text", "text": "--udid"})),
            ("button lock", json!({"type": "button", "button": "lock"})),
            (
                "launch com.example.app",
                json!({"type": "launch", "app_id": "com.example.app"}),
            ),
        ] {
            assert_eq!(parsed(line), Some(action), "{line}");
        }
        for line in [
            "",
            "tap 1",
            "tap -1 2",
            "tap 1 2 --udid other",
            "--session other tap 1 2",
            "swipe 1 2 3 4 5 6",
            "button power",
            "shell id",
            "install app.ipa",
        ] {
            assert_eq!(parsed(line), None, "{line}");
        }
    }
}
