//! Language servers inside the real sandbox (Linux only): the daemon starts the server as a
//! supervised job whose stdin and stdout are a socket, and the four actions answer from it.

#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::time::Duration;

use breacher_contracts::{Diagnostic, Outcome, Position, Range, Sandbox, SandboxAction, Severity};
use breacher_sandbox::bwrap::{BwrapConfig, BwrapSandbox};
use breacher_sandbox::{LspConfig, LspLanguage};

/// A language server in Python, so the test needs nothing built: it reports each line holding
/// `ERROR`, answers hover and definition with where it was asked, and writes down where it runs.
const SERVER: &str = r#"
import json, os, sys

def read():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        name, _, value = line.decode().partition(':')
        headers[name.lower()] = value.strip()
    return json.loads(sys.stdin.buffer.read(int(headers['content-length'])))

def send(message):
    body = json.dumps(message).encode()
    sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n' % len(body) + body)
    sys.stdout.buffer.flush()

with open('/workspace/ls-facts.json', 'w') as facts:
    json.dump({'pid': os.getpid(), 'pid1': open('/proc/1/comm').read().strip()}, facts)

documents = {}
while True:
    message = read()
    if message is None:
        break
    method, params, ident = message.get('method'), message.get('params', {}), message.get('id')
    uri = params.get('textDocument', {}).get('uri')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': ident, 'result': {'capabilities': {}}})
    elif method == 'textDocument/didOpen':
        documents[uri] = (params['textDocument']['text'], params['textDocument']['version'])
    elif method == 'textDocument/didChange':
        documents[uri] = (params['contentChanges'][0]['text'], params['textDocument']['version'])
    elif method == 'textDocument/didSave':
        text, version = documents[uri]
        found = []
        for number, line in enumerate(text.split('\n')):
            at = line.find('ERROR')
            if at >= 0:
                found.append({'range': {'start': {'line': number, 'character': at}, 'end': {'line': number, 'character': at + 5}},
                              'severity': 1, 'code': 'E0001', 'message': 'found ERROR'})
        send({'jsonrpc': '2.0', 'method': 'textDocument/publishDiagnostics',
              'params': {'uri': uri, 'version': version, 'diagnostics': found}})
    elif method == 'textDocument/hover':
        at = params['position']
        send({'jsonrpc': '2.0', 'id': ident, 'result': {'contents': 'hover at %d:%d' % (at['line'], at['character'])}})
    elif method == 'textDocument/definition':
        range_ = {'start': {'line': 0, 'character': 0}, 'end': {'line': 0, 'character': 2}}
        send({'jsonrpc': '2.0', 'id': ident, 'result': [{'uri': uri, 'range': range_}]})
    elif ident is not None and method:
        send({'jsonrpc': '2.0', 'id': ident, 'error': {'code': -32601, 'message': 'unknown'}})
"#;

fn config(workspace: &Path, server: &[&str]) -> BwrapConfig {
    let mut config = common::config(workspace);
    config.lsp = LspConfig {
        commands: vec![(LspLanguage::Rust, server.iter().map(|part| part.to_string()).collect())],
        start_timeout: Duration::from_secs(20),
        request_timeout: Duration::from_secs(10),
        settle_timeout: Duration::from_secs(15),
        max_restarts: 1,
    };
    config
}

fn project(workspace: &Path) {
    std::fs::write(workspace.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");
    std::fs::create_dir_all(workspace.join("src")).expect("src");
    std::fs::write(workspace.join("src/lib.rs"), "fn f() {}\nlet x = ERROR;\n").expect("source");
    std::fs::write(workspace.join("fake-ls.py"), SERVER).expect("server");
}

async fn started(scratch: &common::Scratch, server: &[&str]) -> Option<BwrapSandbox> {
    project(&scratch.workspace());
    let sandbox = common::sandbox_with(config(&scratch.workspace(), server))?;
    let (code, ..) = common::sh(&sandbox, "command -v python3").await;
    if code != Some(0) {
        eprintln!("SKIPPED: python3 is not available inside the sandbox");
        return None;
    }
    Some(sandbox)
}

async fn answer(sandbox: &BwrapSandbox, action: SandboxAction) -> Outcome {
    common::run(sandbox, action).await.expect("the action").outcome
}

fn facts(scratch: &common::Scratch) -> serde_json::Value {
    let text = std::fs::read_to_string(scratch.workspace().join("ls-facts.json")).expect("the server's facts");
    serde_json::from_str(&text).expect("facts are JSON")
}

#[tokio::test]
async fn a_server_inside_the_sandbox_answers_in_the_agents_positions() {
    let scratch = common::Scratch::new("lsp");
    let Some(sandbox) = started(&scratch, &["python3", "/workspace/fake-ls.py"]).await else { return };
    assert!(sandbox.capabilities().lsp);

    let diagnostics = answer(&sandbox, SandboxAction::Diagnostics { paths: vec!["src/lib.rs".into()] }).await;
    let at = |line, column| Position { line, column };
    assert_eq!(
        diagnostics,
        Outcome::Diagnostics {
            diagnostics: vec![Diagnostic {
                path: "src/lib.rs".into(),
                range: Range { start: at(2, 9), end: at(2, 14) },
                severity: Severity::Error,
                message: "found ERROR".into(),
                code: Some("E0001".into()),
            }],
            settled: true,
        }
    );
    let hover = answer(&sandbox, SandboxAction::Hover { path: "src/lib.rs".into(), position: at(2, 9) }).await;
    assert_eq!(hover, Outcome::Hover { text: Some("hover at 1:8".into()) });
    let Outcome::Locations { locations } =
        answer(&sandbox, SandboxAction::Definition { path: "src/lib.rs".into(), position: at(1, 1) }).await
    else {
        panic!("expected locations")
    };
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].range, Range { start: at(1, 1), end: at(1, 3) });

    let host_pid1 = std::fs::read_to_string("/proc/1/comm").expect("the host's init").trim().to_string();
    assert_ne!(facts(&scratch)["pid1"], host_pid1, "the server must run inside the sandbox's own process namespace");
}

#[tokio::test]
async fn a_reset_ends_the_server_and_the_next_query_starts_another() {
    let scratch = common::Scratch::new("lsp-reset");
    let Some(sandbox) = started(&scratch, &["python3", "/workspace/fake-ls.py"]).await else { return };
    let ask = || SandboxAction::Diagnostics { paths: vec!["src/lib.rs".into()] };
    assert!(matches!(answer(&sandbox, ask()).await, Outcome::Diagnostics { .. }));
    let first = facts(&scratch)["pid"].as_u64().expect("a pid");

    sandbox.reset().await.expect("reset");
    let gone = async {
        loop {
            let (code, ..) = common::sh(&sandbox, &format!("kill -0 {first} 2>/dev/null")).await;
            if code != Some(0) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(15), gone).await.expect("the server must end with the reset");

    assert!(matches!(answer(&sandbox, ask()).await, Outcome::Diagnostics { .. }));
    assert_ne!(facts(&scratch)["pid"].as_u64().expect("a pid"), first, "a new server");
}

#[tokio::test]
async fn a_missing_server_or_project_is_an_answer() {
    let scratch = common::Scratch::new("lsp-missing");
    let Some(sandbox) = started(&scratch, &["breacher-no-such-server"]).await else { return };
    let ask = SandboxAction::Diagnostics { paths: vec!["src/lib.rs".into()] };
    let Outcome::NoLanguageServer { why } = answer(&sandbox, ask).await else { panic!("expected no server") };
    assert!(why.contains("breacher-no-such-server"), "{why}");

    std::fs::remove_file(scratch.workspace().join("Cargo.toml")).expect("remove the manifest");
    let ask = SandboxAction::Diagnostics { paths: vec!["src/lib.rs".into()] };
    let Outcome::NoLanguageServer { why } = answer(&sandbox, ask).await else { panic!("expected no server") };
    assert!(why.contains("Cargo.toml"), "{why}");
}
