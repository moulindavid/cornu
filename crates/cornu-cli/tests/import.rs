use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../cornu-import/tests/fixtures")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Output {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|error| panic!("{error} in {}", self.stdout))
    }
}

fn cli_with_input(dir: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cornu-cli"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    Output {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn cli(dir: &Path, args: &[&str]) -> Output {
    cli_with_input(dir, args, "")
}

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let output = cli(dir.path(), &["init", "--name", "Demo"]);
    assert_eq!(output.code, 0, "{}", output.stderr);
    dir
}

fn listed(dir: &Path) -> Vec<String> {
    cli(dir, &["list", "--json"])
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn init_creates_a_workspace_once() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("api");
    let target = target.to_str().unwrap();
    let created = cli(dir.path(), &["init", target, "--json"]).json();
    assert_eq!(created["created"], true);
    assert_eq!(created["name"], "api");
    let again = cli(dir.path(), &["init", target]);
    assert_eq!(again.code, 0);
    assert!(
        again.stdout.contains("already the cornu workspace \"api\""),
        "{}",
        again.stdout
    );
}

#[test]
fn files_are_recognized_and_imported() {
    let dir = workspace();
    let output = cli(
        dir.path(),
        &[
            "import",
            &fixture("postman-v2.1.json"),
            &fixture("postman-environment.json"),
            &fixture("openapi-3.yaml"),
        ],
    );
    assert_eq!(output.code, 0, "{}{}", output.stdout, output.stderr);
    for expected in [
        "✔ Postman collection \"Pet Store\", 9 requests into pet-store",
        "⚠ 2 pre-request or test script(s) skipped",
        "✔ Postman environment \"Pet Store Dev\" into environments/pet-store-dev.toml",
        "✔ OpenAPI / Swagger spec",
    ] {
        assert!(
            output.stdout.contains(expected),
            "{expected} in {}",
            output.stdout
        );
    }
    let paths = listed(dir.path());
    assert!(
        paths.contains(&"pet-store/pets/get-pet".to_owned()),
        "{paths:?}"
    );
    let envs = cli(dir.path(), &["envs", "--json"]).json();
    assert_eq!(envs[0]["name"], "Pet Store Dev");
}

#[test]
fn dry_runs_write_nothing_and_options_place_and_name() {
    let dir = workspace();
    let source = fixture("swagger-2.json");
    let dry = cli(dir.path(), &["import", &source, "--dry-run", "--json"]).json();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["imported"][0]["kind"], "OpenAPI / Swagger spec");
    assert_eq!(dry["imported"][0]["path"], Value::Null);
    assert!(dry["imported"][0]["requests"].as_u64().unwrap() > 0);
    assert!(listed(dir.path()).is_empty());

    std::fs::create_dir(dir.path().join("vendors")).unwrap();
    let output = cli(
        dir.path(),
        &[
            "import", &source, "--into", "vendors", "--name", "Pets", "--json",
        ],
    );
    assert_eq!(output.code, 0, "{}", output.stdout);
    assert_eq!(output.json()["imported"][0]["path"], "vendors/pets");
    assert!(
        listed(dir.path())
            .iter()
            .all(|path| path.starts_with("vendors/pets/"))
    );
}

#[test]
fn curl_commands_come_from_standard_input() {
    let dir = workspace();
    let output = cli_with_input(
        dir.path(),
        &["import", "-", "--json"],
        "curl -X POST https://api.example.com/users -H 'Content-Type: application/json' -d '{\"name\":\"ada\"}'",
    );
    assert_eq!(output.code, 0, "{}{}", output.stdout, output.stderr);
    let imported = &output.json()["imported"][0];
    assert_eq!(imported["kind"], "curl command");
    assert_eq!(imported["name"], "POST /users");
    let list = cli(dir.path(), &["list", "--json"]).json();
    assert_eq!(list[0]["method"], "POST");
    assert_eq!(list[0]["url"], "https://api.example.com/users");
}

#[tokio::test(flavor = "multi_thread")]
async fn urls_discover_the_openapi_spec() {
    let server = MockServer::start().await;
    let spec = std::fs::read_to_string(fixture("swagger-2.json")).unwrap();
    Mock::given(path("/swagger.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(spec))
        .mount(&server)
        .await;
    let dir = workspace();
    let base = server.uri();
    let root = dir.path().to_owned();
    let output = tokio::task::spawn_blocking(move || cli(&root, &["import", &base, "--json"]))
        .await
        .unwrap();
    assert_eq!(output.code, 0, "{}{}", output.stdout, output.stderr);
    let imported = &output.json()["imported"][0];
    assert_eq!(
        imported["found_at"],
        format!("{}/swagger.json", server.uri())
    );
    assert!(!listed(dir.path()).is_empty());
}

#[test]
fn a_bad_source_imports_nothing() {
    let dir = workspace();
    let unknown = dir.path().join("notes.json");
    std::fs::write(&unknown, r#"{"hello": "world"}"#).unwrap();
    let output = cli(
        dir.path(),
        &[
            "import",
            &fixture("postman-v2.1.json"),
            unknown.to_str().unwrap(),
        ],
    );
    assert_eq!(output.code, 2);
    assert!(
        output.stderr.contains("could not tell what") && output.stderr.contains("--kind"),
        "{}",
        output.stderr
    );
    assert!(listed(dir.path()).is_empty());

    let output = cli(dir.path(), &["import", "missing.json", "--json"]);
    assert_eq!(output.code, 2);
    assert!(
        output.json()["error"]
            .as_str()
            .unwrap()
            .contains("could not read missing.json")
    );

    let both = [fixture("postman-v2.1.json"), fixture("swagger-2.json")];
    let output = cli(dir.path(), &["import", &both[0], &both[1], "--name", "X"]);
    assert_eq!(output.code, 2);
    assert!(
        output.stderr.contains("--name takes a single source"),
        "{}",
        output.stderr
    );
}
