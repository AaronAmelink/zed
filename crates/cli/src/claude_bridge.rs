use cli::{
    BridgeMessage, BridgeRequest, BridgeResponse, CLAUDE_BRIDGE_ADDRESS_ENV_VAR_NAME,
    CLAUDE_BRIDGE_PROJECT_ENV_VAR_NAME, CLAUDE_BRIDGE_TOKEN_ENV_VAR_NAME, ClaudeHookInput,
    RequestedLocation,
};
use std::{
    ffi::OsString,
    io::{self, BufRead as _, IsTerminal as _, Read as _, Write as _},
    net::{TcpStream, ToSocketAddrs as _},
    time::Duration,
};

#[derive(Debug, PartialEq, Eq)]
struct BridgeEndpoint {
    address: String,
    token: String,
}

const HOOK_TIMEOUT: Duration = Duration::from_secs(4);
const OPEN_LOCATIONS_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Hook(BridgeEndpoint),
    OpenLocations(BridgeEndpoint),
    NotConnected { exit_code: i32 },
    RegularCli,
}

/// Handles `hook` and `open-locations`. Returns the exit code, or `None` to let
/// the regular CLI run.
pub fn run_if_invoked() -> Option<i32> {
    let mut arguments = std::env::args_os().skip(1);
    let subcommand = arguments.next()?;
    let arguments = arguments.collect::<Vec<_>>();
    let endpoint = std::env::var(CLAUDE_BRIDGE_ADDRESS_ENV_VAR_NAME)
        .ok()
        .zip(std::env::var(CLAUDE_BRIDGE_TOKEN_ENV_VAR_NAME).ok())
        .map(|(address, token)| BridgeEndpoint { address, token });
    let project_id = std::env::var(CLAUDE_BRIDGE_PROJECT_ENV_VAR_NAME)
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    match classify_invocation(
        subcommand.to_str()?,
        !arguments.is_empty(),
        endpoint,
        io::stdin().is_terminal(),
    ) {
        Invocation::Hook(endpoint) => Some(run_hook(&endpoint, project_id)),
        Invocation::OpenLocations(endpoint) => {
            Some(run_open_locations(&endpoint, project_id, arguments))
        }
        Invocation::NotConnected { exit_code } => {
            eprintln!(
                "zed: not connected to a Zed terminal ({CLAUDE_BRIDGE_ADDRESS_ENV_VAR_NAME} is not set)"
            );
            Some(exit_code)
        }
        Invocation::RegularCli => None,
    }
}

fn classify_invocation(
    subcommand: &str,
    has_further_arguments: bool,
    endpoint: Option<BridgeEndpoint>,
    stdin_is_terminal: bool,
) -> Invocation {
    match (subcommand, endpoint) {
        ("hook", Some(endpoint)) => Invocation::Hook(endpoint),
        ("open-locations", Some(endpoint)) => Invocation::OpenLocations(endpoint),
        ("open-locations", None) => Invocation::NotConnected { exit_code: 1 },
        // A lone `hook` with piped input is Claude Code running the hook outside
        // Zed; anything else may be someone opening a file called "hook".
        ("hook", None) if !has_further_arguments && !stdin_is_terminal => {
            Invocation::NotConnected { exit_code: 0 }
        }
        _ => Invocation::RegularCli,
    }
}

/// Hook output is read by Claude Code, so everything here goes to stderr and
/// the exit code is always zero.
fn run_hook(endpoint: &BridgeEndpoint, project_id: Option<u64>) -> i32 {
    let mut raw_input = String::new();
    if let Err(error) = io::stdin().read_to_string(&mut raw_input) {
        eprintln!("zed: could not read hook input: {error}");
        return 0;
    }
    let input = match ClaudeHookInput::parse(&raw_input) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("zed: {error}");
            return 0;
        }
    };
    match send_request(
        endpoint,
        &BridgeRequest::Hook { project_id, input },
        HOOK_TIMEOUT,
    ) {
        Ok(response) if !response.ok => eprintln!("zed: {}", response.message),
        Ok(_) => {}
        Err(error) => eprintln!("zed: could not reach Zed: {error}"),
    }
    0
}

fn run_open_locations(
    endpoint: &BridgeEndpoint,
    project_id: Option<u64>,
    arguments: Vec<OsString>,
) -> i32 {
    let (title, locations) = match parse_open_locations_arguments(arguments) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("zed: {message}");
            return 2;
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("zed: could not determine the working directory: {error}");
            return 1;
        }
    };
    let response = match send_request(
        endpoint,
        &BridgeRequest::OpenLocations {
            project_id,
            cwd,
            title,
            locations,
        },
        OPEN_LOCATIONS_TIMEOUT,
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("zed: could not reach Zed: {error}");
            return 1;
        }
    };

    if !response.opened.is_empty() {
        println!("{}", response.message);
        for location in &response.opened {
            println!("opened {location}");
        }
    }
    for skipped in &response.skipped {
        println!("skipped {}: {}", skipped.location, skipped.reason);
    }
    if response.opened.is_empty() {
        if !response.ok || response.skipped.is_empty() {
            println!("{}", response.message);
        }
        return 1;
    }
    0
}

fn parse_open_locations_arguments(
    arguments: Vec<OsString>,
) -> Result<(String, Vec<RequestedLocation>), String> {
    let mut title = None;
    let mut locations = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let argument = argument
            .into_string()
            .map_err(|argument| format!("argument is not valid UTF-8: {argument:?}"))?;
        if argument == "--title" {
            title = Some(
                arguments
                    .next()
                    .ok_or_else(|| "--title needs a value".to_string())?
                    .into_string()
                    .map_err(|value| format!("title is not valid UTF-8: {value:?}"))?,
            );
        } else if let Some(value) = argument.strip_prefix("--title=") {
            title = Some(value.to_string());
        } else {
            locations.push(
                RequestedLocation::parse(&argument).map_err(|error| error.to_string())?,
            );
        }
    }
    if locations.is_empty() {
        return Err(
            "usage: open-locations [--title TITLE] path[:LINE|:START-END]...".to_string(),
        );
    }
    Ok((title.unwrap_or_else(|| "Locations".to_string()), locations))
}

fn send_request(
    endpoint: &BridgeEndpoint,
    request: &BridgeRequest,
    timeout: Duration,
) -> io::Result<BridgeResponse> {
    let socket_address = endpoint
        .address
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other("the bridge address did not resolve"))?;
    let mut stream = TcpStream::connect_timeout(&socket_address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let message = BridgeMessage {
        token: endpoint.token.clone(),
        request: request.clone(),
    };
    let mut line = serde_json::to_vec(&message).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;

    let mut response_line = String::new();
    io::BufReader::new(stream).read_line(&mut response_line)?;
    serde_json::from_str(&response_line).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn endpoint() -> BridgeEndpoint {
        BridgeEndpoint {
            address: "127.0.0.1:4000".to_string(),
            token: "secret".to_string(),
        }
    }

    #[test]
    fn test_classify_invocation_inside_a_zed_terminal() {
        assert_eq!(
            classify_invocation("hook", false, Some(endpoint()), false),
            Invocation::Hook(endpoint())
        );
        assert_eq!(
            classify_invocation("open-locations", true, Some(endpoint()), true),
            Invocation::OpenLocations(endpoint())
        );
        assert_eq!(
            classify_invocation("a.rs", false, Some(endpoint()), true),
            Invocation::RegularCli
        );
    }

    #[test]
    fn test_classify_invocation_outside_a_zed_terminal() {
        for (has_further_arguments, stdin_is_terminal) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            assert_eq!(
                classify_invocation(
                    "open-locations",
                    has_further_arguments,
                    None,
                    stdin_is_terminal
                ),
                Invocation::NotConnected { exit_code: 1 }
            );
        }
        assert_eq!(
            classify_invocation("hook", false, None, false),
            Invocation::NotConnected { exit_code: 0 }
        );
        assert_eq!(
            classify_invocation("hook", false, None, true),
            Invocation::RegularCli
        );
        assert_eq!(
            classify_invocation("hook", true, None, false),
            Invocation::RegularCli
        );
        assert_eq!(
            classify_invocation("a.rs", false, None, false),
            Invocation::RegularCli
        );
    }

    #[test]
    fn test_parse_open_locations_arguments() {
        let (title, locations) = parse_open_locations_arguments(arguments(&[
            "--title",
            "Callers of foo",
            "a.rs:10-42",
            "b.rs:7",
        ]))
        .unwrap();
        assert_eq!(title, "Callers of foo");
        assert_eq!(locations.len(), 2);
        assert_eq!((locations[0].start_line, locations[0].end_line), (10, 42));
        assert_eq!((locations[1].start_line, locations[1].end_line), (7, 7));

        let (title, _) =
            parse_open_locations_arguments(arguments(&["--title=T", "a.rs"])).unwrap();
        assert_eq!(title, "T");

        assert!(parse_open_locations_arguments(arguments(&["--title", "T"])).is_err());
        assert!(parse_open_locations_arguments(arguments(&["--title"])).is_err());
    }
}
