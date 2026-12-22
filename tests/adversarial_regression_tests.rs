//! Comprehensive regression test suite for adversarial review findings (B-01 through B-21)
//! and production configuration language features.

use std::process::Command;

use hone::importer::{import_yaml, ImportOptions};
use hone::{
    compile_file, emit, format_diff_json, format_source, Compiler, DiffEntry, DiffKind,
    OutputFormat, Value,
};
use tempfile::TempDir;

fn compile_str(source: &str) -> hone::HoneResult<Value> {
    let mut compiler = Compiler::new(".");
    compiler.compile_source(source)
}

fn compile_to_yaml(source: &str) -> hone::HoneResult<String> {
    let val = compile_str(source)?;
    emit(&val, OutputFormat::Yaml)
}

fn write_files(dir: &std::path::Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, content).unwrap();
    }
}

fn hone_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_hone"))
}

// =============================================================================
// 1. YAML Emitter Hardening (B-01, B-02, B-03)
// =============================================================================

#[test]
fn test_yaml_flow_array_quoting_metric_labels_allowlist() {
    // Reproduces kube-state-metrics metricLabelsAllowlist flow-array corruption (B-01)
    let source = r#"
metricLabelsAllowlist: ["pods=[*],nodes=[a,b]", "a,b", "c]d", "e[f", "g{h}"]
"#;
    let yaml = compile_to_yaml(source).unwrap();
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yaml).expect("emitted YAML must be valid");
    let arr = parsed["metricLabelsAllowlist"].as_sequence().unwrap();
    assert_eq!(arr.len(), 5);
    assert_eq!(arr[0].as_str().unwrap(), "pods=[*],nodes=[a,b]");
    assert_eq!(arr[1].as_str().unwrap(), "a,b");
    assert_eq!(arr[2].as_str().unwrap(), "c]d");
    assert_eq!(arr[3].as_str().unwrap(), "e[f");
    assert_eq!(arr[4].as_str().unwrap(), "g{h}");
}

#[test]
fn test_yaml_ambiguous_scalars_roundtrip_as_strings() {
    let source = r#"
s_null_lower: "null"
s_null_title: "Null"
s_null_upper: "NULL"
s_tilde: "~"
s_y: "y"
s_n: "n"
s_yes: "YES"
s_no: "NO"
s_on: "On"
s_off: "OFF"
s_hex: "0x10"
s_octal: "0o17"
s_binary: "0b101"
s_inf: ".inf"
s_ninf: "-.inf"
s_pinf: "+.inf"
s_nan: ".nan"
s_dash: "- item"
s_qmark: "? key"
s_docsep: "---"
s_docend: "..."
s_hash: "val # not a comment"
s_anchor: "&anchor"
s_alias: "*alias"
s_tag: "!custom"
s_directive: "%YAML"
s_date: "2024-01-01"
s_timestamp: "2024-01-01T12:00:00Z"
"#;
    let yaml = compile_to_yaml(source).unwrap();
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yaml).expect("emitted YAML must parse cleanly");
    let map = parsed.as_mapping().unwrap();

    for (k, v) in map {
        assert!(
            v.is_string(),
            "key {:?} should round-trip as YAML string, got {:?}\nYAML:\n{}",
            k,
            v,
            yaml
        );
    }
    assert_eq!(parsed["s_null_title"].as_str(), Some("Null"));
    assert_eq!(parsed["s_y"].as_str(), Some("y"));
    assert_eq!(parsed["s_hex"].as_str(), Some("0x10"));
    assert_eq!(parsed["s_inf"].as_str(), Some(".inf"));
    assert_eq!(parsed["s_dash"].as_str(), Some("- item"));
    assert_eq!(parsed["s_docsep"].as_str(), Some("---"));
    assert_eq!(parsed["s_date"].as_str(), Some("2024-01-01"));
    assert!(
        yaml.contains(r#"s_date: "2024-01-01""#),
        "ISO-8601 date strings must be quoted for YAML 1.1 safety:\n{}",
        yaml
    );
}

#[test]
fn test_yaml_keys_with_special_chars_roundtrip() {
    let source = r#"
"a\\b": 1
"null": 2
"yes": 3
"a,b": 4
"contactpoints.yaml": 5
"a\"b": 6
"#;
    let yaml = compile_to_yaml(source).unwrap();
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yaml).expect("emitted YAML with special keys must parse cleanly");
    let map = parsed.as_mapping().unwrap();
    assert_eq!(
        map.get(serde_yaml::Value::String("a\\b".into()))
            .and_then(|v| v.as_i64()),
        Some(1)
    );
    assert_eq!(
        map.get(serde_yaml::Value::String("null".into()))
            .and_then(|v| v.as_i64()),
        Some(2)
    );
    assert_eq!(
        map.get(serde_yaml::Value::String("yes".into()))
            .and_then(|v| v.as_i64()),
        Some(3)
    );
    assert_eq!(
        map.get(serde_yaml::Value::String("a,b".into()))
            .and_then(|v| v.as_i64()),
        Some(4)
    );
    assert_eq!(
        map.get(serde_yaml::Value::String("contactpoints.yaml".into()))
            .and_then(|v| v.as_i64()),
        Some(5)
    );
    assert_eq!(
        map.get(serde_yaml::Value::String("a\"b".into()))
            .and_then(|v| v.as_i64()),
        Some(6)
    );
}

#[test]
fn test_yaml_multiline_edge_cases_roundtrip() {
    let source = r#"
indented: "  line1\nline2"
double_nl: "hello\n\n"
control: "a\u{0007}b\nc"
"#;
    let yaml = compile_to_yaml(source).unwrap();
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&yaml).expect("multiline edge-case YAML must parse cleanly");
    assert_eq!(parsed["indented"].as_str(), Some("  line1\nline2"));
    assert_eq!(parsed["double_nl"].as_str(), Some("hello\n\n"));
    assert_eq!(parsed["control"].as_str(), Some("a\x07b\nc"));
}

#[test]
fn test_interpolated_triple_string_dedent_matches_plain() {
    let source = r#"
let x = "world"
plain: """
    hello
      indented
    """
interp: """
    hello ${x}
      indented
    """
"#;
    let val = compile_str(source).unwrap();
    let plain = val.get_path(&["plain"]).unwrap().as_str().unwrap();
    let interp = val.get_path(&["interp"]).unwrap().as_str().unwrap();
    assert_eq!(plain, "hello\n  indented\n");
    assert_eq!(
        interp,
        plain.replace("hello", "hello world"),
        "interpolated triple string dedent must match plain triple string"
    );
}

// =============================================================================
// 2. Cache Security & Invalidation + Interpolated Secrets (B-04..B-07)
// =============================================================================

#[test]
fn test_cli_cache_invalidation_on_set_file_secrets_policy_strict() {
    let dir = TempDir::new().unwrap();
    let cache_home = dir.path().join("cache");
    std::fs::create_dir_all(&cache_home).unwrap();

    // (a) --set-file content change invalidates cache
    let data_file = dir.path().join("data.txt");
    let cfg_file = dir.path().join("cfg.hone");
    std::fs::write(&data_file, "v1").unwrap();
    std::fs::write(&cfg_file, "val: args.data\n").unwrap();

    let out1 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args([
            "compile",
            cfg_file.to_str().unwrap(),
            "--set-file",
            &format!("data={}", data_file.display()),
        ])
        .output()
        .unwrap();
    assert!(out1.status.success());
    assert!(String::from_utf8_lossy(&out1.stdout).contains("\"v1\""));

    std::fs::write(&data_file, "v2").unwrap();
    let out2 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args([
            "compile",
            cfg_file.to_str().unwrap(),
            "--set-file",
            &format!("data={}", data_file.display()),
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());
    assert!(
        String::from_utf8_lossy(&out2.stdout).contains("\"v2\""),
        "cache must invalidate when --set-file content changes"
    );

    // (b) secrets-mode placeholder -> error must NOT hit stale cache, and interpolated secret must be caught
    let sec_file = dir.path().join("sec.hone");
    std::fs::write(
        &sec_file,
        "secret tok from \"env:HONE_REG_TEST_TOK\"\nurl: \"https://api?token=${tok}\"\n",
    )
    .unwrap();

    let p1 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args([
            "compile",
            sec_file.to_str().unwrap(),
            "--secrets-mode",
            "placeholder",
        ])
        .output()
        .unwrap();
    assert!(p1.status.success());

    let p2 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args([
            "compile",
            sec_file.to_str().unwrap(),
            "--secrets-mode",
            "error",
        ])
        .output()
        .unwrap();
    assert!(
        !p2.status.success(),
        "--secrets-mode=error must reject interpolated secrets even after placeholder cache hit"
    );

    // (c) --secrets-mode=env must resolve embedded secret, fail when unset, and never persist secret to cache
    let p_unset = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .env_remove("HONE_REG_TEST_TOK")
        .args([
            "compile",
            sec_file.to_str().unwrap(),
            "--allow-env",
            "--secrets-mode",
            "env",
        ])
        .output()
        .unwrap();
    assert!(
        !p_unset.status.success(),
        "--secrets-mode=env must fail when env var is unset"
    );

    let p_set = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .env("HONE_REG_TEST_TOK", "super-secret-value-xyz")
        .args([
            "compile",
            sec_file.to_str().unwrap(),
            "--allow-env",
            "--secrets-mode",
            "env",
        ])
        .output()
        .unwrap();
    assert!(p_set.status.success());
    assert!(
        String::from_utf8_lossy(&p_set.stdout).contains("https://api?token=super-secret-value-xyz")
    );

    // Verify secret value was NEVER written to any cache file on disk
    for entry in walk_files(&cache_home) {
        let content = std::fs::read_to_string(&entry).unwrap_or_default();
        assert!(
            !content.contains("super-secret-value-xyz"),
            "cache file {:?} must never contain resolved env secret!",
            entry
        );
    }

    // (d) --ignore-policy -> normal must NOT hit stale cache
    let pol_file = dir.path().join("pol.hone");
    std::fs::write(
        &pol_file,
        "policy no_root deny when output.root == true { \"no root\" }\nroot: true\n",
    )
    .unwrap();
    let pol1 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args(["compile", pol_file.to_str().unwrap(), "--ignore-policy"])
        .output()
        .unwrap();
    assert!(pol1.status.success());
    let pol2 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args(["compile", pol_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !pol2.status.success(),
        "deny policy must fail even after --ignore-policy was cached"
    );

    // (e) warn policy cached -> --strict must still fail
    let warn_file = dir.path().join("warn.hone");
    std::fs::write(
        &warn_file,
        "policy warn_root warn when output.root == true { \"warn root\" }\nroot: true\n",
    )
    .unwrap();
    let w1 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args(["compile", warn_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(w1.status.success());
    let w2 = hone_bin()
        .env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", dir.path())
        .args(["compile", warn_file.to_str().unwrap(), "--strict"])
        .output()
        .unwrap();
    assert!(
        !w2.status.success(),
        "--strict must fail even on cached warn-policy compilation"
    );
}

fn walk_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.extend(walk_files(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

// =============================================================================
// 3. Evaluator & Compiler Semantics (B-08..B-13)
// =============================================================================

#[test]
fn test_for_pair_destructuring_over_array_of_objects() {
    // Reproduces B-08: K8s tolerations / Kafka instances array-of-objects iteration
    let source = r#"
let tolerations = [
  { key: "dedicated", value: "kafka", effect: "NoSchedule" },
  { key: "spot", value: "true", effect: "NoExecute" },
]
rendered: [for (i, t) in tolerations { "${i}:${t.key}=${t.value}" }]
"#;
    let val = compile_str(source).unwrap();
    assert_eq!(
        val.get_path(&["rendered"]),
        Some(&Value::Array(vec![
            Value::String("0:dedicated=kafka".into()),
            Value::String("1:spot=true".into()),
        ]))
    );
}

#[test]
fn test_for_when_filter() {
    let source = r#"
let items = [
  { name: "a", enabled: true },
  { name: "b", enabled: false },
  { name: "c", enabled: true },
]
active: [for x in items when x.enabled { x.name }]
evens: for n in range(0, 6) when n % 2 == 0 { n }
"#;
    let val = compile_str(source).unwrap();
    assert_eq!(
        val.get_path(&["active"]),
        Some(&Value::Array(vec![
            Value::String("a".into()),
            Value::String("c".into()),
        ]))
    );
    assert_eq!(
        val.get_path(&["evens"]),
        Some(&Value::Array(vec![
            Value::Int(0),
            Value::Int(2),
            Value::Int(4),
        ]))
    );
}

#[test]
fn test_from_replace_append_and_alias() {
    let dir = TempDir::new().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "base.hone",
                r#"
ports: [80, 443]
db {
  host: "base-db"
  port: 5432
  ssl: true
}
labels: { env: "base", tier: "web" }
"#,
            ),
            (
                "prod.hone",
                r#"
from "./base.hone" as base

ports +: [8443]
db {
  host: "prod-db"
}
labels !: { env: "prod" }
inherited_host: base.db.host
"#,
            ),
        ],
    );

    let val = compile_file(dir.path().join("prod.hone")).unwrap();
    assert_eq!(
        val.get_path(&["ports"]),
        Some(&Value::Array(vec![
            Value::Int(80),
            Value::Int(443),
            Value::Int(8443),
        ]))
    );
    assert_eq!(
        val.get_path(&["db", "host"]),
        Some(&Value::String("prod-db".into()))
    );
    assert_eq!(val.get_path(&["db", "port"]), Some(&Value::Int(5432)));
    assert_eq!(
        val.get_path(&["labels", "env"]),
        Some(&Value::String("prod".into()))
    );
    assert_eq!(
        val.get_path(&["labels", "tier"]),
        None,
        "!: must replace base object rather than deep-merging"
    );
    assert_eq!(
        val.get_path(&["inherited_host"]),
        Some(&Value::String("base-db".into()))
    );
}

#[test]
fn test_spread_and_for_body_deep_merge() {
    let source = r#"
let patch = { db: { port: 5433 } }
db {
  host: "localhost"
  port: 5432
}
...patch

let extras = [
  { name: "db", cfg: { ssl: true } },
]
for e in extras {
  [e.name]: e.cfg
}
"#;
    let val = compile_str(source).unwrap();
    assert_eq!(
        val.get_path(&["db", "host"]),
        Some(&Value::String("localhost".into()))
    );
    assert_eq!(val.get_path(&["db", "port"]), Some(&Value::Int(5433)));
    assert_eq!(val.get_path(&["db", "ssl"]), Some(&Value::Bool(true)));
}

#[test]
fn test_named_import_typo_errors_but_schema_import_succeeds() {
    let dir = TempDir::new().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "lib.hone",
                r#"
schema Cfg { name: string }
let real_val = 42
"#,
            ),
            (
                "bad.hone",
                r#"
import { real_vall } from "./lib.hone"
x: real_vall
"#,
            ),
            (
                "good.hone",
                r#"
import { Cfg, real_val } from "./lib.hone"
use Cfg
name: "ok-${real_val}"
"#,
            ),
        ],
    );

    assert!(compile_file(dir.path().join("bad.hone")).is_err());
    let ok = compile_file(dir.path().join("good.hone")).unwrap();
    assert_eq!(ok.get_path(&["name"]), Some(&Value::String("ok-42".into())));
}

#[test]
fn test_unique_typed_and_substring_negative_index() {
    let source = r#"
u: unique([1, "1", true, "true", 1, "1"])
s1: substring("hello", -3)
s2: substring("hello", 1, -1)
"#;
    let val = compile_str(source).unwrap();
    assert_eq!(
        val.get_path(&["u"]),
        Some(&Value::Array(vec![
            Value::Int(1),
            Value::String("1".into()),
            Value::Bool(true),
            Value::String("true".into()),
        ]))
    );
    assert_eq!(val.get_path(&["s1"]), Some(&Value::String("llo".into())));
    assert_eq!(val.get_path(&["s2"]), Some(&Value::String("ell".into())));
}

// =============================================================================
// 4. Production Builtins, Syntax, & Lexical Closures
// =============================================================================

#[test]
fn test_production_config_builtins() {
    let source = r#"
let cfg = {
  cloud: {
    aws: { region: "eu-west-1", enabled: false }
  }
  items: [{ host: "a.local" }, { host: "b.local" }]
}
d1: dig(cfg, "cloud", "aws", "region", "us-east-1")
d1_dot: dig(cfg, "cloud.aws.region", "us-east-1")
d2: dig(cfg, "cloud.aws.missing", "fallback")
d3: dig(cfg, "cloud", "aws", "enabled", true)
d4: dig(cfg, "items", 1, "host", "none")
d4_dot: dig(cfg, "items.1.host", "none")

c1: coalesce(null, "", "first", "second")
c2: coalesce(null, false, true)
c3: coalesce(null, 0, 99)

b1: parse_bool("false")
b2: parse_bool("TRUE")
b3: parse_bool("no")
b4: parse_bool("1")

dm: deep_merge({ a: { x: 1, y: 2 } }, { a: { y: 9, z: 3 } })

let parsed_yaml = from_yaml("name: acme\nreplicas: 3\n")
fy_name: parsed_yaml.name
fy_rep: parsed_yaml.replicas
ty_roundtrip: from_yaml(to_yaml({ k: "a,b", n: 7 })).k

rm1: regex_match("^24\\.(8|10)$", "24.8")
rm2: regex_match("^24\\.(8|10)$", "23.1")
rr: regex_replace("v1.2.3-rc1", "[^a-zA-Z0-9]+", "-")

tp: trim_prefix("https://example.com", "https://")
ts: trim_suffix("example.com/", "/")
tt: title("hello_world acme-cloud")
om: omit({ a: 1, b: 2, c: 3 }, ["b"])
pk: pick({ a: 1, b: 2, c: 3 }, ["a", "c"])
"#;
    let val = compile_str(source).unwrap();
    assert_eq!(
        val.get_path(&["d1"]),
        Some(&Value::String("eu-west-1".into()))
    );
    assert_eq!(
        val.get_path(&["d1_dot"]),
        Some(&Value::String("eu-west-1".into()))
    );
    assert_eq!(
        val.get_path(&["d2"]),
        Some(&Value::String("fallback".into()))
    );
    assert_eq!(val.get_path(&["d3"]), Some(&Value::Bool(false)));
    assert_eq!(
        val.get_path(&["d4"]),
        Some(&Value::String("b.local".into()))
    );
    assert_eq!(
        val.get_path(&["d4_dot"]),
        Some(&Value::String("b.local".into()))
    );

    assert_eq!(val.get_path(&["c1"]), Some(&Value::String("first".into())));
    assert_eq!(val.get_path(&["c2"]), Some(&Value::Bool(false)));
    assert_eq!(val.get_path(&["c3"]), Some(&Value::Int(0)));

    assert_eq!(val.get_path(&["b1"]), Some(&Value::Bool(false)));
    assert_eq!(val.get_path(&["b2"]), Some(&Value::Bool(true)));
    assert_eq!(val.get_path(&["b3"]), Some(&Value::Bool(false)));
    assert_eq!(val.get_path(&["b4"]), Some(&Value::Bool(true)));

    assert_eq!(val.get_path(&["dm", "a", "x"]), Some(&Value::Int(1)));
    assert_eq!(val.get_path(&["dm", "a", "y"]), Some(&Value::Int(9)));
    assert_eq!(val.get_path(&["dm", "a", "z"]), Some(&Value::Int(3)));

    assert_eq!(
        val.get_path(&["fy_name"]),
        Some(&Value::String("acme".into()))
    );
    assert_eq!(val.get_path(&["fy_rep"]), Some(&Value::Int(3)));
    assert_eq!(
        val.get_path(&["ty_roundtrip"]),
        Some(&Value::String("a,b".into()))
    );

    assert_eq!(val.get_path(&["rm1"]), Some(&Value::Bool(true)));
    assert_eq!(val.get_path(&["rm2"]), Some(&Value::Bool(false)));
    assert_eq!(
        val.get_path(&["rr"]),
        Some(&Value::String("v1-2-3-rc1".into()))
    );

    assert_eq!(
        val.get_path(&["tp"]),
        Some(&Value::String("example.com".into()))
    );
    assert_eq!(
        val.get_path(&["ts"]),
        Some(&Value::String("example.com".into()))
    );
    assert_eq!(
        val.get_path(&["tt"]),
        Some(&Value::String("Hello_World Acme-Cloud".into()))
    );
    assert_eq!(val.get_path(&["om", "a"]), Some(&Value::Int(1)));
    assert_eq!(val.get_path(&["om", "b"]), None);
    assert_eq!(val.get_path(&["pk", "a"]), Some(&Value::Int(1)));
    assert_eq!(val.get_path(&["pk", "b"]), None);
    assert_eq!(val.get_path(&["pk", "c"]), Some(&Value::Int(3)));

    // Also verify variadic string form of omit/pick
    let v2 = compile_str(
        "om: omit({ a: 1, b: 2, c: 3 }, \"a\", \"c\")\npk: pick({ a: 1, b: 2, c: 3 }, \"b\")\n",
    )
    .unwrap();
    assert_eq!(v2.get_path(&["om", "b"]), Some(&Value::Int(2)));
    assert_eq!(v2.get_path(&["om", "a"]), None);
    assert_eq!(v2.get_path(&["pk", "b"]), Some(&Value::Int(2)));
}

#[test]
fn test_member_access_optional_chaining_quoted_blocks_and_keyword_fields() {
    let source = r#"
fn get_cfg() {
  { "type": "s3", "from": "2024-01-01", nested: { host: "h1" } }
}
let arr = [{ name: "first" }]
let empty = null

m1: arr[0].name
m2: get_cfg().nested.host
m3: get_cfg().type
m4: get_cfg().from
o1: empty?.a?.b ?? "safe"
o2: get_cfg()?.nested?.host
o3: get_cfg()?.missing?.deep ?? "none"

"contactpoints.yaml" {
  apiVersion: 1
}
"#;
    let val = compile_str(source).unwrap();
    assert_eq!(val.get_path(&["m1"]), Some(&Value::String("first".into())));
    assert_eq!(val.get_path(&["m2"]), Some(&Value::String("h1".into())));
    assert_eq!(val.get_path(&["m3"]), Some(&Value::String("s3".into())));
    assert_eq!(
        val.get_path(&["m4"]),
        Some(&Value::String("2024-01-01".into()))
    );
    assert_eq!(val.get_path(&["o1"]), Some(&Value::String("safe".into())));
    assert_eq!(val.get_path(&["o2"]), Some(&Value::String("h1".into())));
    assert_eq!(val.get_path(&["o3"]), Some(&Value::String("none".into())));
    assert_eq!(
        val.get_path(&["contactpoints.yaml", "apiVersion"]),
        Some(&Value::Int(1))
    );
}

#[test]
fn test_multi_statement_fn_and_lexical_closures_and_module_calls() {
    let dir = TempDir::new().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "utils.hone",
                r#"
let prefix = "acme"
fn internal_join(a, b) {
  "${a}-${b}"
}
fn service_name(svc) {
  assert len(svc) > 0 : "service name required"
  let clean = lower(trim(svc))
  internal_join(prefix, clean)
}
"#,
            ),
            (
                "main.hone",
                r#"
import "./utils.hone" as utils
import { service_name } from "./utils.hone"

let prefix = "HIJACKED"
let name = "app"
fn local_label(x) {
  "${name}-${x}"
}

from_mod: utils.service_name("  Portal ")
from_named: service_name("API")
local_loop: [for name in ["a", "b"] { local_label(name) }]
"#,
            ),
        ],
    );

    let val = compile_file(dir.path().join("main.hone")).unwrap();
    assert_eq!(
        val.get_path(&["from_mod"]),
        Some(&Value::String("acme-portal".into()))
    );
    assert_eq!(
        val.get_path(&["from_named"]),
        Some(&Value::String("acme-api".into()))
    );
    assert_eq!(
        val.get_path(&["local_loop"]),
        Some(&Value::Array(vec![
            Value::String("app-a".into()),
            Value::String("app-b".into()),
        ]))
    );
}

// =============================================================================
// 5. Multi-Document Stdout & Sub-Doc From/Import/Use (B-16)
// =============================================================================

#[test]
fn test_multidoc_stdout_and_subdoc_from_import_use() {
    let dir = TempDir::new().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "base.hone",
                r#"
replicas: 2
image: "nginx:1.25"
"#,
            ),
            (
                "schemas.hone",
                r#"
schema Svc {
  name: string
  replicas: int(1, 10)
  ...
}
"#,
            ),
            (
                "stack.hone",
                r#"
import "./schemas.hone" as s

---web
from "./base.hone"
use s.Svc
name: "web"
replicas: 3

---worker
from "./base.hone"
use s.Svc
name: "worker"
"#,
            ),
        ],
    );

    let out = hone_bin()
        .args([
            "compile",
            dir.path().join("stack.hone").to_str().unwrap(),
            "--format",
            "yaml",
            "--no-cache",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--- # web"), "stdout:\n{}", stdout);
    assert!(stdout.contains("--- # worker"), "stdout:\n{}", stdout);
    assert!(stdout.contains("replicas: 3"), "stdout:\n{}", stdout);
    assert!(stdout.contains("replicas: 2"), "stdout:\n{}", stdout);
    assert!(
        stdout.contains("image: \"nginx:1.25\""),
        "stdout:\n{}",
        stdout
    );
}

// =============================================================================
// 6. Schema & Type System Upgrades (B-15, B-17)
// =============================================================================

#[test]
fn test_schema_rich_types_map_enum_transitive_nullable_float_and_cycle_guard() {
    let dir = TempDir::new().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "types.hone",
                r#"
type Cloud = "aws" | "azure" | "gcp"
type Labels = map<string>
"#,
            ),
            (
                "mid.hone",
                r#"
import "./types.hone"
schema Cluster {
  cloud: Cloud
  labels: Labels
  tags: array<string>
  ratio: float(0.0, 1.0)
  optional_domain?: string
}
"#,
            ),
            (
                "app.hone",
                r#"
import "./mid.hone" as m
use m.Cluster

cloud: "aws"
labels: { env: "prod", team: "platform" }
tags: ["v1", "v2"]
ratio: 1
optional_domain: null
"#,
            ),
            (
                "bad_enum.hone",
                r#"
import "./mid.hone" as m
use m.Cluster

cloud: "digitalocean"
labels: { env: "prod" }
tags: ["v1"]
ratio: 0.5
"#,
            ),
            (
                "bad_map.hone",
                r#"
import "./mid.hone" as m
use m.Cluster

cloud: "aws"
labels: { count: 123 }
tags: ["v1"]
ratio: 0.5
"#,
            ),
            (
                "cycle.hone",
                r#"
schema A extends B { a: string }
schema B extends A { b: string }
use A
a: "ok"
b: "ok"
"#,
            ),
        ],
    );

    assert!(compile_file(dir.path().join("app.hone")).is_ok());
    assert!(compile_file(dir.path().join("bad_enum.hone")).is_err());
    assert!(compile_file(dir.path().join("bad_map.hone")).is_err());
    assert!(compile_file(dir.path().join("cycle.hone")).is_ok());
}

#[test]
fn test_cross_file_from_schema_error_does_not_panic_or_out_of_bounds() {
    let dir = TempDir::new().unwrap();
    write_files(
        dir.path(),
        &[
            (
                "base.hone",
                r#"
# padding to ensure byte offsets are far larger than child.hone
# ............................................................
# ............................................................
# ............................................................
port: "not-a-number"
"#,
            ),
            (
                "child.hone",
                r#"
from "./base.hone"
schema S { port: int }
use S
"#,
            ),
        ],
    );

    let err = compile_file(dir.path().join("child.hone")).unwrap_err();
    let rendered = format!("{:?}", miette::Report::new(err));
    assert!(
        !rendered.contains("OutOfBounds"),
        "rendered error must not have OutOfBounds span:\n{}",
        rendered
    );
}

#[test]
fn test_expect_rejects_typo_type_name() {
    let res = compile_str("expect args.env: strng = \"dev\"\nenv: args.env\n");
    assert!(res.is_err(), "unknown expect type 'strng' must be rejected");
}

// =============================================================================
// 7. Formatter, Importer, & Differ Hardening (B-18..B-21)
// =============================================================================

#[test]
fn test_formatter_preserves_open_schema_literal_dollar_and_multi_field_for() {
    let source = r#"
schema Open {
  "type": string
  items: array<string>
  mode: "deny" | "legacy"
  ...
}

fn calc(x) {
  let y = x + 1
  y * 2
}

literal: '${AWS_SECRET_ACCESS_KEY}'
rows: [
  for x in [1, 2, 3] when x > 1 {
    a: x
    b: calc(x)
  },
]
"contactpoints.yaml" {
  v: 1
}
"#;
    let formatted1 = format_source(source).unwrap();
    assert!(
        formatted1.contains("..."),
        "open schema marker must be kept:\n{}",
        formatted1
    );
    assert!(
        formatted1.contains("\"type\": string"),
        "reserved schema field must stay quoted:\n{}",
        formatted1
    );
    assert!(
        formatted1.contains("\\${AWS_SECRET_ACCESS_KEY}"),
        "literal dollar-brace must be escaped:\n{}",
        formatted1
    );

    // Must be idempotent and compile to the exact same values!
    let formatted2 = format_source(&formatted1).unwrap();
    assert_eq!(formatted1, formatted2, "formatter must be idempotent");

    let v_orig = compile_str(source).unwrap();
    let v_fmt = compile_str(&formatted1).unwrap();
    assert_eq!(v_orig, v_fmt);
    assert_eq!(
        v_fmt.get_path(&["literal"]),
        Some(&Value::String("${AWS_SECRET_ACCESS_KEY}".into()))
    );
}

#[test]
fn test_importer_reserved_keywords_and_dollar_braces_roundtrip() {
    let yaml_input = r#"
secret: "my-secret-name"
policy: "deny"
variant: "prod"
expect: "something"
fn: "handler"
aws_key: "${AWS_SECRET_ACCESS_KEY}"
script: |
  #!/bin/sh
  echo "${HOME}"
  echo "done"
contactpoints.yaml:
  apiVersion: 1
  type: "alert"
"#;
    let hone_src = import_yaml(yaml_input, &ImportOptions::new()).unwrap();
    let compiled = compile_str(&hone_src)
        .unwrap_or_else(|e| panic!("imported Hone failed to compile:\n{}\nerr: {}", hone_src, e));
    let emitted = emit(&compiled, OutputFormat::Yaml).unwrap();

    let orig_val: serde_yaml::Value = serde_yaml::from_str(yaml_input).unwrap();
    let roundtrip_val: serde_yaml::Value = serde_yaml::from_str(&emitted).unwrap();
    assert_eq!(orig_val, roundtrip_val);
}

#[test]
fn test_diff_json_properly_escapes_special_chars() {
    let entries = vec![DiffEntry {
        path: "a.\"b\\c\"".to_string(),
        kind: DiffKind::Changed {
            left: Value::String("line1\n\"line2\"".into()),
            right: Value::String("ok\\path".into()),
        },
    }];
    let json_str = format_diff_json(&entries);
    let parsed: serde_json::Value = serde_json::from_str(&json_str)
        .unwrap_or_else(|e| panic!("invalid JSON diff: {}\n{}", e, json_str));
    assert_eq!(parsed[0]["path"], "a.\"b\\c\"");
    assert_eq!(parsed[0]["left"], "line1\n\"line2\"");
    assert_eq!(parsed[0]["right"], "ok\\path");
}

#[test]
fn test_compile_at_ref_in_git_subdirectory() {
    let dir = TempDir::new().unwrap();
    let sub = dir.path().join("configs/prod");
    std::fs::create_dir_all(&sub).unwrap();
    let file = sub.join("app.hone");
    std::fs::write(&file, "replicas: 1\n").unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init"]);
    run_git(&["config", "user.email", "test@hone.dev"]);
    run_git(&["config", "user.name", "Hone Test"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial"]);

    // Modify working copy
    std::fs::write(&file, "replicas: 5\n").unwrap();

    let old_val = hone::compile_at_ref(&file.canonicalize().unwrap(), "HEAD").unwrap();
    assert_eq!(old_val.get_path(&["replicas"]), Some(&Value::Int(1)));
}

#[test]
fn test_multiline_function_calls_params_and_parens() {
    let source = r#"
fn combine(
  a,
  b,
  c,
) {
  (
    a + b + c
  )
}

result: combine(
  1,
  2,
  3,
)
"#;
    let val = compile_str(source).unwrap();
    assert_eq!(val.get_path(&["result"]), Some(&Value::Int(6)));
}
