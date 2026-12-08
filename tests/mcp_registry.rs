use jsonschema::validator_for;
use serde_json::Value;

const SERVER: &str = include_str!("../server.json");
const SCHEMA: &str = include_str!("fixtures/mcp-registry/server.schema.json");
const DOCKERFILE: &str = include_str!("../Dockerfile");
const RELEASE: &str = include_str!("../.github/workflows/release.yml");
const LABEL: &str = "LABEL io.modelcontextprotocol.server.name=";

fn server() -> Value {
    serde_json::from_str(SERVER).expect("server.json is JSON")
}

fn field<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("server.json has no string at {pointer}"))
}

fn label_name(dockerfile: &str) -> Option<&str> {
    dockerfile
        .lines()
        .find_map(|line| line.trim().strip_prefix(LABEL))
        .map(|name| name.trim().trim_matches('"'))
}

#[test]
fn server_json_matches_the_registry_schema() {
    let schema: Value = serde_json::from_str(SCHEMA).expect("the schema is JSON");
    let validator = validator_for(&schema).expect("the schema compiles");
    let server = server();
    let errors: Vec<String> = validator
        .iter_errors(&server)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "server.json breaks the schema: {errors:?}"
    );
    assert_eq!(
        field(&server, "/$schema"),
        "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "server.json names the schema kept in tests/fixtures"
    );
}

#[test]
fn the_schema_rejects_a_description_over_100_characters() {
    let schema: Value = serde_json::from_str(SCHEMA).expect("the schema is JSON");
    let validator = validator_for(&schema).expect("the schema compiles");
    let mut server = server();
    server["description"] = Value::String("x".repeat(101));
    assert!(
        !validator.is_valid(&server),
        "the copy of the schema must check the description length"
    );
}

#[test]
fn server_json_lists_the_ghcr_image() {
    let server = server();
    assert_eq!(field(&server, "/name"), "io.github.gabrielkoerich/brain");
    let packages = server["packages"].as_array().expect("packages is a list");
    assert_eq!(packages.len(), 1, "one package, the image");
    assert_eq!(field(&server, "/packages/0/registryType"), "oci");
    let identifier = field(&server, "/packages/0/identifier");
    assert_eq!(
        identifier,
        format!(
            "ghcr.io/gabrielkoerich/brain:v{}",
            field(&server, "/version")
        ),
        "the image tag follows the version the release stamps"
    );
}

#[test]
fn the_dockerfile_label_names_the_server() {
    assert_eq!(
        label_name(DOCKERFILE),
        Some(field(&server(), "/name")),
        "the registry refuses an image whose label differs from the name in server.json"
    );
}

#[test]
fn a_label_that_differs_from_the_name_is_caught() {
    let other = DOCKERFILE.replace(
        "io.github.gabrielkoerich/brain\"",
        "io.github.someone/brain\"",
    );
    assert_ne!(label_name(&other), Some(field(&server(), "/name")));
}

#[test]
fn the_release_stamps_server_json_before_it_builds_the_image() {
    let job = RELEASE
        .split_once("\n  build-image:")
        .expect("release.yml has a build-image job")
        .1;
    let job = job.split_once("\n  release:").map_or(job, |(job, _)| job);
    let stamp = job
        .find(".version = $v | .packages[0].identifier = $image")
        .expect("build-image stamps the version and the image into server.json");
    let build = job
        .find("docker/build-push-action")
        .expect("build-image builds the image");
    assert!(stamp < build, "the stamp runs before the build");
    assert!(
        job.contains("--arg image \"ghcr.io/${GITHUB_REPOSITORY}:${VERSION}\""),
        "the identifier is the tag build-image pushes"
    );
}

#[test]
fn the_release_publishes_the_stamped_entry_after_the_release_exists() {
    let job = RELEASE
        .split_once("\n  publish-mcp:")
        .expect("release.yml has a publish-mcp job")
        .1;
    assert!(
        job.contains("needs: [check-release, release]"),
        "it runs after the image and the release exist"
    );
    assert!(
        job.contains("id-token: write"),
        "the OIDC login needs the run's token"
    );
    let stamp = job
        .find(".version = $v | .packages[0].identifier = $image")
        .expect("publish-mcp stamps the version and the image into server.json");
    let verify = job
        .find("cosign verify-blob")
        .expect("the publisher is verified before it runs");
    let login = job
        .find("./mcp-publisher login github-oidc")
        .expect("publish-mcp logs in with OIDC");
    let publish = job
        .find("./mcp-publisher publish")
        .expect("publish-mcp publishes");
    assert!(stamp < publish && verify < login && login < publish);
    assert!(
        job.contains("--arg image \"ghcr.io/${GITHUB_REPOSITORY}:${VERSION}\""),
        "the identifier is the tag build-image pushes"
    );
}
