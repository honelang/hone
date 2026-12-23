#!/usr/bin/env python3
"""Generate Hone schema files directly from official Kubernetes OpenAPI specs.

Downloads OpenAPI v3 specifications directly from the official
kubernetes/kubernetes repository (api/openapi-spec/v3/) — or OpenAPI v2
(api/openapi-spec/swagger.json) when --source v2 is passed — and generates
curated Hone schema files for common K8s resource types.

Usage:
    python3 scripts/generate-k8s-schemas.py [--version 1.38] [--output lib/k8s]
    python3 scripts/generate-k8s-schemas.py --version 1.38 --source v2
    python3 scripts/generate-k8s-schemas.py --version 1.38 --spec /path/to/openapi-v3-dir
"""

import argparse
import glob
import json
import os
import sys
import urllib.request

# Hone reserved words that must be quoted as field names
# (kept in sync with TokenKind::keyword_from_str in src/lexer/token.rs)
RESERVED_WORDS = {
    "let", "when", "else", "for", "import", "from", "true", "false", "null",
    "assert", "type", "schema", "variant", "expect", "secret", "policy",
    "deny", "warn", "use", "in", "as", "fn", "extends", "doc",
}

# Official kubernetes/kubernetes api/openapi-spec/v3/ files covering CURATED
OPENAPI_V3_FILES = [
    "api__v1_openapi.json",
    "apis__apps__v1_openapi.json",
    "apis__batch__v1_openapi.json",
    "apis__networking.k8s.io__v1_openapi.json",
    "apis__rbac.authorization.k8s.io__v1_openapi.json",
]

K8S_RAW_BASE = "https://raw.githubusercontent.com/kubernetes/kubernetes"

SHARED_TYPE_ALIASES = {"IntOrString", "Quantity", "K8sName", "K8sDnsLabel"}

# Curated list of definitions to include, grouped by output file.
# Keys are output file names, values are lists of K8s definition suffixes
# (after "io.k8s.api." or "io.k8s.apimachinery.").
CURATED = {
    "_meta": [
        "pkg.apis.meta.v1.ObjectMeta",
        "pkg.apis.meta.v1.LabelSelector",
        "pkg.apis.meta.v1.LabelSelectorRequirement",
    ],
    "core": [
        "core.v1.PodSpec",
        "core.v1.PodTemplateSpec",
        "core.v1.Container",
        "core.v1.ContainerPort",
        "core.v1.EnvVar",
        "core.v1.EnvVarSource",
        "core.v1.VolumeMount",
        "core.v1.Volume",
        "core.v1.ConfigMapVolumeSource",
        "core.v1.SecretVolumeSource",
        "core.v1.EmptyDirVolumeSource",
        "core.v1.PersistentVolumeClaimVolumeSource",
        "core.v1.HostPathVolumeSource",
        "core.v1.ResourceRequirements",
        "core.v1.Probe",
        "core.v1.HTTPGetAction",
        "core.v1.TCPSocketAction",
        "core.v1.ExecAction",
        "core.v1.SecurityContext",
        "core.v1.ServiceSpec",
        "core.v1.ServicePort",
        "core.v1.ConfigMap",
        "core.v1.Secret",
        "core.v1.Service",
        "core.v1.PersistentVolumeClaim",
        "core.v1.PersistentVolumeClaimSpec",
        "core.v1.Pod",
        "core.v1.Namespace",
        "core.v1.ServiceAccount",
        "core.v1.KeyToPath",
        "core.v1.ObjectFieldSelector",
        "core.v1.ConfigMapKeySelector",
        "core.v1.SecretKeySelector",
        "core.v1.ResourceFieldSelector",
    ],
    "apps": [
        "apps.v1.Deployment",
        "apps.v1.DeploymentSpec",
        "apps.v1.DaemonSet",
        "apps.v1.DaemonSetSpec",
        "apps.v1.StatefulSet",
        "apps.v1.StatefulSetSpec",
        "apps.v1.ReplicaSet",
        "apps.v1.ReplicaSetSpec",
    ],
    "batch": [
        "batch.v1.Job",
        "batch.v1.JobSpec",
        "batch.v1.CronJob",
        "batch.v1.CronJobSpec",
        "batch.v1.JobTemplateSpec",
    ],
    "networking": [
        "networking.v1.Ingress",
        "networking.v1.IngressSpec",
        "networking.v1.IngressRule",
        "networking.v1.HTTPIngressRuleValue",
        "networking.v1.HTTPIngressPath",
        "networking.v1.IngressBackend",
        "networking.v1.IngressServiceBackend",
        "networking.v1.ServiceBackendPort",
        "networking.v1.IngressTLS",
        "networking.v1.NetworkPolicy",
        "networking.v1.NetworkPolicySpec",
        "networking.v1.NetworkPolicyIngressRule",
        "networking.v1.NetworkPolicyEgressRule",
        "networking.v1.NetworkPolicyPeer",
        "networking.v1.NetworkPolicyPort",
    ],
    "rbac": [
        "rbac.v1.Role",
        "rbac.v1.ClusterRole",
        "rbac.v1.RoleBinding",
        "rbac.v1.ClusterRoleBinding",
        "rbac.v1.PolicyRule",
        "rbac.v1.RoleRef",
        "rbac.v1.Subject",
    ],
}

TYPE_MAP = {
    "string": "string",
    "integer": "int",
    "number": "float",
    "boolean": "bool",
    "object": "object",
    "array": "array",
}


def normalize_version(raw_version):
    """Normalize a version argument into (dir_version, git_tag).

    Examples:
        "1.33"   -> ("v1.33", "v1.33.0")
        "v1.33"  -> ("v1.33", "v1.33.0")
        "1.33.4" -> ("v1.33.4", "v1.33.4")
    """
    ver = raw_version.lstrip("v")
    parts = ver.split(".")
    if len(parts) == 2:
        return f"v{ver}", f"v{ver}.0"
    return f"v{ver}", f"v{ver}"


def extract_schemas_from_doc(doc):
    """Extract schema dictionary from either OpenAPI v3 or OpenAPI v2 / Swagger JSON."""
    if "components" in doc and "schemas" in doc["components"]:
        return doc["components"]["schemas"]
    if "definitions" in doc:
        return doc["definitions"]
    return {}


def load_definitions_from_path(spec_path):
    """Load OpenAPI v3/v2 definitions from a local JSON file or directory."""
    if os.path.isdir(spec_path):
        merged = {}
        files = sorted(glob.glob(os.path.join(spec_path, "*.json")))
        if not files:
            raise SystemExit(f"No .json files found in {spec_path}")
        for fp in files:
            with open(fp) as f:
                merged.update(extract_schemas_from_doc(json.load(f)))
        return merged, f"local directory ({spec_path})"

    with open(spec_path) as f:
        doc = json.load(f)
    spec_label = "OpenAPI v3" if "components" in doc else "OpenAPI v2"
    return extract_schemas_from_doc(doc), f"local {spec_label} ({os.path.basename(spec_path)})"


def download_definitions(git_tag, source):
    """Download official OpenAPI definitions directly from kubernetes/kubernetes."""
    if source == "v2":
        url = f"{K8S_RAW_BASE}/{git_tag}/api/openapi-spec/swagger.json"
        print(f"Downloading {url}")
        with urllib.request.urlopen(url) as resp:
            doc = json.loads(resp.read())
        return extract_schemas_from_doc(doc), f"kubernetes/kubernetes {git_tag} (OpenAPI v2)"

    merged = {}
    for filename in OPENAPI_V3_FILES:
        url = f"{K8S_RAW_BASE}/{git_tag}/api/openapi-spec/v3/{filename}"
        print(f"Downloading {url}")
        with urllib.request.urlopen(url) as resp:
            doc = json.loads(resp.read())
        merged.update(extract_schemas_from_doc(doc))
    return merged, f"kubernetes/kubernetes {git_tag} (OpenAPI v3)"


def extract_ref_key(ref_str):
    """Convert '#/components/schemas/io.k8s...' or '#/definitions/io.k8s...' to full key."""
    return ref_str.rsplit("/", 1)[-1]


def schema_name(full_key):
    """Convert io.k8s.api.apps.v1.Deployment -> Deployment"""
    return full_key.rsplit(".", 1)[-1]


def schema_field_name(name):
    """Format a field name for use inside a schema definition.

    Hone reserved words must be quoted in schema field names.
    """
    if name in RESERVED_WORDS:
        return f'"{name}"'
    return name


def resolve_ref(ref_str, included_names, definitions):
    """Resolve a $ref to a Hone schema/alias name, primitive type, or 'object'."""
    full_key = extract_ref_key(ref_str)
    name = schema_name(full_key)
    if name in included_names:
        return name
    # Unwrap non-included primitive aliases such as meta.v1.Time (string)
    target = definitions.get(full_key)
    if isinstance(target, dict) and not target.get("properties"):
        raw_type = extract_type(target.get("type"))
        if raw_type in ("string", "integer", "number", "boolean"):
            return TYPE_MAP[raw_type]
    return "object"


def extract_type(type_val):
    """Extract type from string or nullable array form."""
    if isinstance(type_val, str):
        return type_val
    if isinstance(type_val, list):
        non_null = [t for t in type_val if t != "null"]
        if len(non_null) == 1:
            return non_null[0]
    return None


def map_type(prop_schema, included_names, definitions):
    """Convert an OpenAPI / JSON Schema property to a Hone type expression."""
    if not isinstance(prop_schema, dict):
        return "object"

    # Direct $ref
    if "$ref" in prop_schema:
        return resolve_ref(prop_schema["$ref"], included_names, definitions)

    # allOf (OpenAPI v3 wraps $ref in allOf when siblings like description/default exist)
    if "allOf" in prop_schema:
        items = prop_schema["allOf"]
        if items:
            return map_type(items[0], included_names, definitions)

    # oneOf / anyOf (IntOrString, Quantity, nullable unions)
    for key in ("oneOf", "anyOf"):
        if key in prop_schema:
            types = []
            for item in prop_schema[key]:
                t = extract_type(item.get("type")) if isinstance(item, dict) else None
                if t:
                    types.append(t)
            non_null = [t for t in types if t != "null"]
            if set(non_null) == {"string", "integer"}:
                return "IntOrString"
            if set(non_null) == {"string", "number"}:
                return "Quantity"
            if len(non_null) == 1:
                return TYPE_MAP.get(non_null[0], non_null[0])
            return "object"

    # Direct type
    raw_type = prop_schema.get("type")
    type_str = extract_type(raw_type)

    if type_str == "string":
        return "string"
    elif type_str == "integer":
        return "int"
    elif type_str == "number":
        return "float"
    elif type_str == "boolean":
        return "bool"
    elif type_str == "array":
        items = prop_schema.get("items", {})
        item_type = map_type(items, included_names, definitions)
        return f"array<{item_type}>"
    elif type_str == "object":
        add_props = prop_schema.get("additionalProperties")
        if isinstance(add_props, dict) and any(
            k in add_props for k in ("type", "$ref", "allOf", "oneOf", "anyOf")
        ):
            val_type = map_type(add_props, included_names, definitions)
            return f"map<{val_type}>"
        return "object"
    elif type_str is None:
        return "object"

    return "object"


def generate_schema(name, definition, included_names, definitions):
    """Generate a single Hone schema definition."""
    props = definition.get("properties", {})
    required = set(definition.get("required", []))

    if not props:
        return None

    lines = [f"schema {name} {{"]
    # Sort properties alphabetically, quoting reserved words
    for prop_name in sorted(props.keys()):
        prop_schema = props[prop_name]
        type_str = map_type(prop_schema, included_names, definitions)
        field = schema_field_name(prop_name)
        opt = "" if prop_name in required else "?"
        lines.append(f"  {field}{opt}: {type_str}")

    lines.append("  ...")
    lines.append("}")
    return "\n".join(lines)


def build_full_key_map(definitions):
    """Build map from short suffix to full definition key."""
    result = {}
    for key in definitions:
        # io.k8s.api.apps.v1.Deployment -> apps.v1.Deployment
        for prefix in ("io.k8s.api.", "io.k8s.apimachinery."):
            if key.startswith(prefix):
                suffix = key[len(prefix):]
                result[suffix] = key
                break
    return result


def collect_schema_refs(prop_schema, included_names, deps):
    """Recursively collect referenced schema/type names from a property schema."""
    if not isinstance(prop_schema, dict):
        return

    if "$ref" in prop_schema:
        ref_name = schema_name(extract_ref_key(prop_schema["$ref"]))
        if ref_name in included_names:
            deps.add(ref_name)

    for key in ("allOf", "oneOf", "anyOf"):
        if key in prop_schema:
            types = []
            for item in prop_schema[key]:
                collect_schema_refs(item, included_names, deps)
                if isinstance(item, dict):
                    t = extract_type(item.get("type"))
                    if t:
                        types.append(t)
            non_null = {t for t in types if t != "null"}
            if non_null == {"string", "integer"}:
                deps.add("IntOrString")
            elif non_null == {"string", "number"}:
                deps.add("Quantity")

    if "items" in prop_schema:
        collect_schema_refs(prop_schema["items"], included_names, deps)

    add_props = prop_schema.get("additionalProperties")
    if isinstance(add_props, dict):
        collect_schema_refs(add_props, included_names, deps)


def find_dependencies(definition, included_names):
    """Find which included schemas or shared type aliases this definition references."""
    deps = set()
    for prop_schema in definition.get("properties", {}).values():
        collect_schema_refs(prop_schema, included_names, deps)
    return deps


def generate_types_file(source_label):
    """Generate _types.hone with shared type aliases."""
    return f"""# Kubernetes shared type aliases
#
# Generated from {source_label}.
# Common constrained types used across K8s resource schemas.
# Import these in your .hone files alongside the resource schemas.

type IntOrString = int | string
type Quantity = string | number
type K8sName = string(1, 253)
type K8sDnsLabel = string(1, 63)
"""


def generate_file(
    file_name,
    suffixes,
    definitions,
    key_map,
    all_included_names,
    file_schemas,
    source_label,
):
    """Generate a single .hone schema file."""
    lines = [
        f"# Kubernetes {file_name} schemas (auto-generated)",
        "#",
        f"# Generated from {source_label}.",
        "# Do not edit manually -- regenerate with scripts/generate-k8s-schemas.py",
        "",
    ]

    # Determine which files we need to import
    imports_needed = set()
    schemas_in_this_file = set()
    for suffix in suffixes:
        full_key = key_map.get(suffix)
        if full_key and full_key in definitions:
            schemas_in_this_file.add(schema_name(full_key))

    for suffix in suffixes:
        full_key = key_map.get(suffix)
        if not full_key or full_key not in definitions:
            continue
        definition = definitions[full_key]
        deps = find_dependencies(definition, all_included_names)
        for dep in deps:
            if dep in SHARED_TYPE_ALIASES:
                imports_needed.add("_types")
            elif dep not in schemas_in_this_file:
                for other_file, other_schemas in file_schemas.items():
                    if dep in other_schemas and other_file != file_name:
                        imports_needed.add(other_file)
                        break

    # Write imports
    for imp in sorted(imports_needed):
        lines.append(f'import "./{imp}.hone" as {imp.lstrip("_")}')
    if imports_needed:
        lines.append("")

    # Write schemas
    schemas_written = []
    for suffix in suffixes:
        full_key = key_map.get(suffix)
        if not full_key or full_key not in definitions:
            print(f"  WARNING: {suffix} not found in definitions", file=sys.stderr)
            continue
        name = schema_name(full_key)
        definition = definitions[full_key]
        schema_str = generate_schema(name, definition, all_included_names, definitions)
        if schema_str:
            if schemas_written:
                lines.append("")
            lines.append(schema_str)
            schemas_written.append(name)

    lines.append("")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(
        description="Generate Hone K8s schema library from official kubernetes/kubernetes OpenAPI specs"
    )
    parser.add_argument(
        "--version",
        default="1.38",
        help="Kubernetes version (e.g. 1.38 or 1.38.0; default: 1.38)",
    )
    parser.add_argument(
        "--output",
        default="lib/k8s",
        help="Output directory (default: lib/k8s)",
    )
    parser.add_argument(
        "--source",
        choices=("v3", "v2"),
        default="v3",
        help="Official Kubernetes OpenAPI spec version to download (default: v3)",
    )
    parser.add_argument(
        "--spec",
        "--definitions",
        dest="spec",
        help="Path to a local OpenAPI v3 directory, OpenAPI v3 file, or swagger.json (skip download)",
    )
    args = parser.parse_args()

    dir_version, git_tag = normalize_version(args.version)
    out_dir = os.path.join(args.output, dir_version)

    # Load definitions
    if args.spec:
        print(f"Loading OpenAPI definitions from {args.spec}")
        definitions, source_label = load_definitions_from_path(args.spec)
    else:
        definitions, source_label = download_definitions(git_tag, args.source)

    print(f"Loaded {len(definitions)} definitions from {source_label}")

    # Build key map
    key_map = build_full_key_map(definitions)

    # Collect all included schema names
    all_included_names = set(SHARED_TYPE_ALIASES)
    file_schemas = {}
    for file_name, suffixes in CURATED.items():
        schemas = set()
        for suffix in suffixes:
            full_key = key_map.get(suffix)
            if full_key:
                name = schema_name(full_key)
                all_included_names.add(name)
                schemas.add(name)
        file_schemas[file_name] = schemas

    # Create output directory
    os.makedirs(out_dir, exist_ok=True)

    # Generate _types.hone
    types_content = generate_types_file(source_label)
    types_path = os.path.join(out_dir, "_types.hone")
    with open(types_path, "w") as f:
        f.write(types_content)
    print(f"  wrote {types_path}")

    # Generate each file
    total_schemas = 0
    for file_name, suffixes in CURATED.items():
        content = generate_file(
            file_name,
            suffixes,
            definitions,
            key_map,
            all_included_names,
            file_schemas,
            source_label,
        )
        file_path = os.path.join(out_dir, f"{file_name}.hone")
        with open(file_path, "w") as f:
            f.write(content)
        count = content.count("schema ")
        total_schemas += count
        print(f"  wrote {file_path} ({count} schemas)")

    print(f"\nDone: {total_schemas} schemas in {out_dir}/")


if __name__ == "__main__":
    main()
