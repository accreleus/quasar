//! Compose parity (ADR 0008 consequences; architecture §5.3): the rendered node-agent
//! specification must equal the `quasar-node-agent` service of `deploy/docker-compose.yml`
//! (plus `deploy/docker-compose.nvidia.yml` on NVIDIA), evaluated with a `.env` holding the
//! same machine inputs, except for the differences listed in `ALLOWED`, each with its
//! reason. A device, mount or environment entry added to the Compose files and not to the
//! recipe (or the reverse) fails here. In the spirit of the control plane's
//! `TestEnrollHostComposeMatchesBase`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use quasar_recovery::recipe::{
    names, render, secrets, ContainerSpec, GpuFacts, GpuVendor, HostDevices, ImageRef, Inputs,
    Role, SecretMounts,
};
use serde_yaml::Value;

const AGENT_IMAGE: &str = "registry.example.invalid/quasar/quasar-node-agent@sha256:bb22000000000000000000000000000000000000000000000000000000000000";
const SERVICE: &str = "quasar-node-agent";

/// `(kind, item, vendor, reason)`. `kind` is `-env`/`+env` (removed from/added to
/// Compose's environment), `-bind`/`+bind`, `-device`, or `-key` (a Compose-only service
/// key). `vendor` scopes a difference to one GPU vendor's machine (`none`: no GPU), or `*`.
const ALLOWED: &[(&str, &str, &str, &str)] = &[
    ("-env", "CONTROL_PLANE_URL", "*", "the enrollment string carries the control-plane URL, as in enroll-host.sh's agent-only stack"),
    ("-env", "ENROLLMENT_TOKEN", "*", "secrets reach containers only as read-only files (D5): the string arrives as QUASAR_ENROLLMENT_FILE"),
    ("+env", "QUASAR_ENROLLMENT_FILE", "*", "the enrollment string, delivered as a file in the agent's secrets volume (D5)"),
    ("+env", "QUASAR_RECOVERY_SOCKET", "*", "the agent socket: how an owned agent reaches its recovery actor (D6(a))"),
    ("+bind", "quasar-node-agent-secrets:/run/quasar-secrets:ro", "*", "the agent's per-service secrets volume, read-only (D5)"),
    ("+bind", "quasar-recovery-agent:/run/quasar-recovery:ro", "*", "the agent-socket volume, read-only in the agent (D6(a))"),
    ("-key", "depends_on", "*", "Compose-only start ordering; a GPU host has no local control plane"),
    ("-device", "/dev/dri", "none", "the engine refuses a container naming a device the host lacks; readiness reports the missing GPU"),
    ("-bind", "/var/lib/quasar/compat-tools:/var/lib/quasar/compat-tools", "*", "this test renders revision 1; revision 5 binds the compatibility-tools root (recipe_golden)"),
    ("-env", "QUASAR_COMPAT_TOOLS_ROOT", "*", "revision 5 sets it, beside the template root (recipe_golden)"),
    ("-env", "QUASAR_WT_PORT", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES), so the recipe carries no default"),
    ("-env", "QUASAR_WT_UNAUTH_PER_SOURCE", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
    ("-env", "QUASAR_PYROWAVE_CPU_INPUT", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
    ("-env", "QUASAR_WT_AUDIO_PACING", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
    ("-env", "QUASAR_WEBRTC_PACER", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
    ("-env", "QUASAR_WT_CAPACITY", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
    ("-env", "QUASAR_WT_REF_RECOVERY", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
    ("-env", "QUASAR_HOTLOAD_CROSS_TRANSPORT", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
    ("-env", "QUASAR_NON_REF_P", "*", "an agent variable on an owned install: reconfigure sets it (AGENT_VARIABLES)"),
];

fn deploy(file: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../deploy")
        .join(file);
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap())
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Compose variable interpolation: `${V}`, `${V:-d}`, `${V-d}`, `${V:+a}`, `${V+a}`,
/// `${V:?m}`, `${V?m}`, nested in defaults. A required variable that is missing evaluates
/// to a marker the comparison will show.
fn interpolate(s: &str, env: &BTreeMap<&str, String>) -> String {
    let mut out = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            let (mut depth, mut j) = (0, i);
            loop {
                if bytes[j] == b'$' && bytes.get(j + 1) == Some(&b'{') {
                    depth += 1;
                    j += 2;
                    continue;
                }
                if bytes[j] == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                j += 1;
            }
            let inner = &s[i + 2..j];
            let name_end = inner
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(inner.len());
            let (name, rest) = inner.split_at(name_end);
            let value = env.get(name);
            let set = value.is_some();
            let non_empty = value.is_some_and(|v| !v.is_empty());
            let own = || value.cloned().unwrap_or_default();
            out += &match rest {
                "" => own(),
                r if r.starts_with(":-") => {
                    if non_empty {
                        own()
                    } else {
                        interpolate(&r[2..], env)
                    }
                }
                r if r.starts_with('-') => {
                    if set {
                        own()
                    } else {
                        interpolate(&r[1..], env)
                    }
                }
                r if r.starts_with(":+") => {
                    if non_empty {
                        interpolate(&r[2..], env)
                    } else {
                        String::new()
                    }
                }
                r if r.starts_with('+') => {
                    if set {
                        interpolate(&r[1..], env)
                    } else {
                        String::new()
                    }
                }
                r if r.starts_with(":?") || r.starts_with('?') => {
                    if non_empty {
                        own()
                    } else {
                        format!("<required {name}>")
                    }
                }
                r => panic!("unsupported interpolation {r:?} in {s:?}"),
            };
            i = j + 1;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

#[derive(Debug, Default, PartialEq)]
struct Shape {
    image: String,
    entrypoint: Option<Vec<String>>,
    network_mode: Option<String>,
    cap_add: BTreeSet<String>,
    init: bool,
    env: BTreeMap<String, String>,
    binds: BTreeSet<String>,
    devices: BTreeSet<String>,
    device_cgroup_rules: BTreeSet<String>,
    restart: String,
    gpus_all: bool,
    /// `host:container` published ports.
    ports: BTreeSet<String>,
    keys: BTreeSet<String>,
}

fn strings(v: &Value, env: &BTreeMap<&str, String>) -> Vec<String> {
    v.as_sequence()
        .unwrap()
        .iter()
        .map(|x| interpolate(x.as_str().unwrap(), env))
        .collect()
}

fn bind_of(short: &str) -> String {
    match short.splitn(3, ':').collect::<Vec<_>>()[..] {
        [s, t] => format!("{s}:{t}"),
        [s, t, "ro"] => format!("{s}:{t}:ro"),
        [s, t, "rw"] => format!("{s}:{t}"),
        _ => panic!("volume {short:?}"),
    }
}

fn device_of(short: &str) -> String {
    match short.split(':').collect::<Vec<_>>()[..] {
        [h] => format!("{h}:{h}:rwm"),
        [h, c] => format!("{h}:{c}:rwm"),
        [h, c, p] => format!("{h}:{c}:{p}"),
        _ => panic!("device {short:?}"),
    }
}

/// Merge the service definitions as Compose does for `-f base -f overlay`.
fn compose_shape(files: &[Value], env: &BTreeMap<&str, String>) -> Shape {
    compose_service_shape(files, SERVICE, env)
}

fn compose_service_shape(files: &[Value], service: &str, env: &BTreeMap<&str, String>) -> Shape {
    let mut shape = Shape::default();
    let mut binds: BTreeMap<String, String> = BTreeMap::new();
    for doc in files {
        let svc = &doc["services"][service];
        for (key, value) in svc.as_mapping().unwrap() {
            let key = key.as_str().unwrap();
            shape.keys.insert(key.to_owned());
            match key {
                "image" => shape.image = interpolate(value.as_str().unwrap(), env),
                "entrypoint" => shape.entrypoint = Some(strings(value, env)),
                "network_mode" => shape.network_mode = Some(value.as_str().unwrap().into()),
                "cap_add" => shape.cap_add.extend(strings(value, env)),
                "init" => shape.init = value.as_bool().unwrap(),
                "restart" => shape.restart = value.as_str().unwrap().into(),
                "gpus" => shape.gpus_all = value.as_str() == Some("all"),
                "device_cgroup_rules" => shape.device_cgroup_rules.extend(strings(value, env)),
                "devices" => shape.devices.extend(strings(value, env).iter().map(|d| device_of(d))),
                "volumes" => {
                    for v in strings(value, env) {
                        let b = bind_of(&v);
                        let target = b.split(':').nth(1).unwrap().to_owned();
                        binds.insert(target, b);
                    }
                }
                "environment" => {
                    for (k, v) in value.as_mapping().unwrap() {
                        let k = k.as_str().unwrap().to_owned();
                        match v {
                            // A bare key passes the shell's value, and the .env sets none.
                            Value::Null => {
                                shape.env.remove(&k);
                            }
                            Value::String(s) => {
                                shape.env.insert(k, interpolate(s, env));
                            }
                            other => {
                                shape.env.insert(k, other.as_str().map(str::to_owned).unwrap_or_else(|| serde_yaml::to_string(other).unwrap().trim().to_owned()));
                            }
                        }
                    }
                }
                "depends_on" | "healthcheck" => {}
                "ports" => {
                    for p in strings(value, env) {
                        shape.ports.insert(p);
                    }
                }
                other => panic!("the parity test does not understand Compose key {other:?}: teach it, or allowlist it"),
            }
        }
    }
    shape.binds = binds.into_values().collect();
    shape
}

fn spec_shape(spec: &ContainerSpec) -> Shape {
    Shape {
        image: spec.image.clone(),
        entrypoint: spec.entrypoint.clone(),
        network_mode: spec.network_mode.clone(),
        cap_add: spec.cap_add.iter().cloned().collect(),
        init: spec.init,
        env: spec.env.clone(),
        binds: spec.binds.iter().map(|b| b.to_engine()).collect(),
        devices: spec
            .devices
            .iter()
            .map(|d| format!("{}:{}:{}", d.host, d.container, d.permissions))
            .collect(),
        device_cgroup_rules: spec.device_cgroup_rules.iter().cloned().collect(),
        restart: serde_json::to_value(spec.restart)
            .unwrap()
            .as_str()
            .unwrap()
            .into(),
        gpus_all: spec.gpus.len() == 1
            && spec.gpus[0].count == -1
            && spec.gpus[0].capabilities == vec![vec!["gpu".to_string()]],
        ports: spec
            .ports
            .iter()
            .map(|p| format!("{}:{}", p.host_port, p.container_port))
            .collect(),
        keys: BTreeSet::new(),
    }
}

fn inputs(vendor: Option<GpuVendor>) -> Inputs {
    let render_node = match vendor {
        Some(GpuVendor::Amd) => Some("/dev/dri/renderD129"),
        Some(_) => Some("/dev/dri/renderD128"),
        None => None,
    };
    Inputs {
        unknown: Default::default(),
        installation_id: "5f0c1e0e-0c5a-4d1b-9a2f-3e4d5c6b7a89".into(),
        node_name: "gpu-host-01".into(),
        home_root: "/srv/quasar/homes".into(),
        template_root: "/srv/quasar/templates".into(),
        docker_socket: "/var/run/docker.sock".into(),
        gpu: GpuFacts {
            cdi: false,
            unknown: Default::default(),
            vendor,
            render_node: render_node.map(str::to_owned),
            gpus_served: vendor == Some(GpuVendor::Nvidia),
            fallback: None,
        },
        devices: HostDevices {
            unknown: Default::default(),
            kernel_log: false,
            engine_rootless: false,
            host_sysfs: false,
            dri_nodes: vec![],
            sound: false,
            i2c: Vec::new(),
            logind: false,
            console_audio: false,
            console_vt: false,
            udev_data: None,
            host_sound: None,
            fuse: false,
            dri: vendor.is_some(),
            uinput: true,
            kmsg: true,
        },
        control: None,
        socket_dir: None,
        trust: Default::default(),
        enroll: Default::default(),
        app: Default::default(),
        console: false,
        console_vt_kept: false,
        agent_variables: Default::default(),
    }
}

/// The `.env` an operator would write for the same machine: the machine inputs under the
/// names Compose reads them by.
fn dotenv(i: &Inputs) -> BTreeMap<&'static str, String> {
    let mut env = BTreeMap::from([
        ("NODE_NAME", i.node_name.clone()),
        ("QUASAR_HOME_ROOT", i.home_root.clone()),
        ("QUASAR_TEMPLATE_ROOT", i.template_root.clone()),
        ("QUASAR_AGENT_IMAGE", AGENT_IMAGE.to_string()),
    ]);
    if let Some(node) = &i.gpu.render_node {
        env.insert("QUASAR_RENDER_NODE", node.clone());
    }
    env
}

fn differences(compose: &Shape, rendered: &Shape) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    let mut scalar = |what: &str, a: String, b: String| {
        if a != b {
            out.insert((format!("~{what}"), format!("{a} != {b}")));
        }
    };
    scalar("image", compose.image.clone(), rendered.image.clone());
    scalar(
        "entrypoint",
        format!("{:?}", compose.entrypoint),
        format!("{:?}", rendered.entrypoint),
    );
    scalar(
        "network_mode",
        format!("{:?}", compose.network_mode),
        format!("{:?}", rendered.network_mode),
    );
    scalar("init", compose.init.to_string(), rendered.init.to_string());
    scalar("restart", compose.restart.clone(), rendered.restart.clone());
    scalar(
        "gpus",
        compose.gpus_all.to_string(),
        rendered.gpus_all.to_string(),
    );
    scalar(
        "cap_add",
        format!("{:?}", compose.cap_add),
        format!("{:?}", rendered.cap_add),
    );
    scalar(
        "device_cgroup_rules",
        format!("{:?}", compose.device_cgroup_rules),
        format!("{:?}", rendered.device_cgroup_rules),
    );
    for (k, v) in &compose.env {
        match rendered.env.get(k) {
            None => {
                out.insert(("-env".into(), k.clone()));
            }
            Some(r) if r != v => {
                out.insert(("~env".into(), format!("{k}: compose {v:?}, recipe {r:?}")));
            }
            _ => {}
        }
    }
    for k in rendered
        .env
        .keys()
        .filter(|k| !compose.env.contains_key(*k))
    {
        out.insert(("+env".into(), k.clone()));
    }
    for b in compose.binds.difference(&rendered.binds) {
        out.insert(("-bind".into(), b.clone()));
    }
    for b in rendered.binds.difference(&compose.binds) {
        out.insert(("+bind".into(), b.clone()));
    }
    for d in compose.devices.difference(&rendered.devices) {
        out.insert(("-device".into(), d.split(':').next().unwrap().to_owned()));
    }
    for d in rendered.devices.difference(&compose.devices) {
        out.insert(("+device".into(), d.clone()));
    }
    for p in compose.ports.difference(&rendered.ports) {
        out.insert(("-port".into(), p.clone()));
    }
    for p in rendered.ports.difference(&compose.ports) {
        out.insert(("+port".into(), p.clone()));
    }
    for key in ["depends_on", "healthcheck"] {
        if compose.keys.contains(key) {
            out.insert(("-key".into(), key.into()));
        }
    }
    out
}

const CONTROL_IMAGE: &str = "registry.example.invalid/quasar/quasar-control-plane@sha256:aa11000000000000000000000000000000000000000000000000000000000000";
const NOT_ON_OWNED: &str = "empty unless an operator sets it in deploy/.env; an owned install takes no such input in this release, so the control plane's own default applies (docs/configuration.md \"Seed\")";

/// `(kind, item, reason)` for the control plane, as `ALLOWED` for the agent.
const ALLOWED_CONTROL_PLANE: &[(&str, &str, &str)] = &[
    ("-env", "DATABASE_URL", "the database is named by its parts and the password is a file (D5): QUASAR_DATABASE_*"),
    ("+env", "QUASAR_DATABASE_HOST", "the database by its parts, so the password can be a file"),
    ("+env", "QUASAR_DATABASE_PORT", "the database by its parts"),
    ("+env", "QUASAR_DATABASE_USER", "the database by its parts"),
    ("+env", "QUASAR_DATABASE_NAME", "the database by its parts"),
    ("+env", "QUASAR_DATABASE_SSLMODE", "the database by its parts"),
    ("+env", "QUASAR_DATABASE_PASSWORD_FILE", "secrets reach containers only as read-only files (D5)"),
    ("-env", "QUASAR_SECRET_KEY", "generated at install and delivered as a file (D5)"),
    ("+env", "QUASAR_SECRET_KEY_FILE", "secrets reach containers only as read-only files (D5)"),
    ("+env", "QUASAR_LOCAL_ENROLLMENT_FILE", "the combined host's single-use local enrollment token, as a file"),
    ("+env", "QUASAR_LOCAL_ENROLLMENT_NODE_NAME", "the node name the local token is bound to"),
    ("+env", "QUASAR_MACHINE_ROLE", "the machine's shape, which the control plane serves as machine_role"),
    ("+env", "QUASAR_MACHINE_NODE_NAME", "the machine's node name, served as machine_node_name"),
    ("~env", "QUASAR_ENV: compose \"\", recipe \"production\"", "an owned control plane refuses the dev-only agent-auth mint at boot"),
    ("+env", "QUASAR_RECOVERY_CONTROL_SOCKET", "the control socket: how the control plane reaches its machine's recovery actor (D6(a))"),
    ("+bind", "/var/lib/docker/volumes/quasar-recovery-agent/_data/control:/run/quasar-recovery:ro", "the control socket's directory, and nothing else of the socket volume"),
    ("-bind", "quasar-control-tls:/var/lib/quasar-control", "the same state under the owned install's volume name"),
    ("+bind", "quasar-control-data:/var/lib/quasar-control", "the control plane's TLS pair and artwork cache, a named volume that outlives every replacement"),
    ("+bind", "quasar-control-plane-secrets:/run/quasar-secrets:ro", "the control plane's per-service secrets volume, read-only (D5)"),
    ("-env", "QUASAR_WEB_ROOT", "the published control-plane image sets it (Dockerfile.control.prod)"),
    ("-key", "depends_on", "Compose-only start ordering; the recovery actor waits for Postgres to be healthy instead"),
    ("-key", "healthcheck", "revision 1 leaves it to the image's (Dockerfile.control.prod); revision 3 carries Compose's (the_control_planes_own_healthcheck_is_the_compose_definitions)"),
    ("-env", "BOOTSTRAP_ADMIN_EMAIL", "the first admin claims the instance with the per-boot setup token instead"),
    ("-env", "BOOTSTRAP_ADMIN_USERNAME", "the first admin claims the instance with the per-boot setup token instead"),
    ("-env", "BOOTSTRAP_ADMIN_PASSWORD", "the first admin claims the instance with the per-boot setup token instead"),
];

/// Compose knobs that are empty by default and that an owned install does not take
/// (`NOT_ON_OWNED`).
const COMPOSE_ONLY_KNOBS: &[&str] = &[
    "QUASAR_TLS_CERT",
    "QUASAR_TLS_KEY",
    "QUASAR_STORAGE_PROVIDER",
    "QUASAR_LIBRARY_PROVIDERS",
    "QUASAR_PLACEMENT_POLICY",
    "QUASAR_ICE_SERVERS",
    "QUASAR_MIN_GSTREAMER_VERSION",
    "QUASAR_DEV_AGENT_AUTH",
    "PUBLIC_BASE_URL",
    "QUASAR_SECRET_KEY_PREVIOUS",
    "QUASAR_STEAMGRIDDB_API_KEY",
    "QUASAR_ARTWORK_PROVIDER",
    "QUASAR_ARTWORK_DIR",
    "QUASAR_ARTWORK_MAX_BYTES",
    "QUASAR_ARTWORK_SWEEP_INTERVAL",
    "QUASAR_PLATFORM_RELEASE_REPO",
    "QUASAR_PLATFORM_RELEASE_API",
    "QUASAR_PLATFORM_RELEASE_ASSET_HOSTS",
    "QUASAR_PLATFORM_RELEASE_TOKEN",
    "QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL",
    "QUASAR_PLATFORM_RELEASE_WEBHOOK_SECRET",
    "QUASAR_PLATFORM_WEBHOOK_HOSTS",
    "QUASAR_PLATFORM_REGISTRY",
    "QUASAR_IMAGE_REGISTRY_HOSTS",
    // This test renders revision 1; revision 4 renders it (recipe_golden).
    "QUASAR_HSTS_MAX_AGE",
    // Likewise, from revision 5.
    "QUASAR_PLAY_DOCUMENT",
    // Likewise, from revision 6.
    "QUASAR_AGENT_REGISTER_TIMEOUT_S",
];

/// A combined machine's control plane at `revision`, and the inputs it was rendered from.
fn control_plane_at(revision: u32) -> (Inputs, ContainerSpec) {
    use quasar_recovery::recipe::{ControlInputs, DatabaseInputs};
    let mut inputs = inputs(Some(GpuVendor::Amd));
    inputs.control = Some(ControlInputs {
        unknown: Default::default(),
        machine_role: quasar_recovery::recipe::ControlRole::Combined,
        trusted_proxies: None,
        hsts_max_age: None,
        play_document: None,
        agent_register_timeout_s: None,
        http_port: 8080,
        tls_port: 8443,
        public_host: Some("quasar.example.invalid".into()),
        tls_hosts: None,
        database: DatabaseInputs::Owned,
    });
    inputs.socket_dir = Some("/var/lib/docker/volumes/quasar-recovery-agent/_data".into());
    let secrets = SecretMounts {
        volume: Some(names::CONTROL_PLANE_SECRETS_VOLUME.into()),
        files: BTreeSet::from([
            secrets::DATABASE_PASSWORD.to_string(),
            secrets::SECRET_KEY.to_string(),
            secrets::LOCAL_ENROLLMENT.to_string(),
        ]),
    };
    let spec = render(
        Role::ControlPlane,
        revision,
        &inputs,
        &ImageRef::parse(CONTROL_IMAGE).unwrap(),
        &secrets,
    )
    .unwrap();
    (inputs, spec)
}

#[test]
fn the_rendered_control_plane_matches_the_compose_definition_except_the_listed_differences() {
    let base = deploy("docker-compose.yml");
    let (inputs, spec) = control_plane_at(1);
    let dotenv = BTreeMap::from([
        ("QUASAR_CONTROL_IMAGE", CONTROL_IMAGE.to_string()),
        ("POSTGRES_PASSWORD", "from-the-env-file".to_string()),
        ("QUASAR_PUBLIC_HOST", "quasar.example.invalid".to_string()),
        ("QUASAR_HOME_ROOT", inputs.home_root.clone()),
    ]);
    let mut compose = compose_service_shape(&[base], "quasar-control-plane", &dotenv);
    // Compose puts the service on its project network; the recipe's is quasar-platform.
    compose.network_mode = compose
        .network_mode
        .or(Some(names::PLATFORM_NETWORK.into()));
    let rendered = spec_shape(&spec);
    let found = differences(&compose, &rendered);
    let mut allowed: BTreeSet<(String, String)> = ALLOWED_CONTROL_PLANE
        .iter()
        .map(|(k, i, _)| (k.to_string(), i.to_string()))
        .collect();
    for knob in COMPOSE_ONLY_KNOBS {
        allowed.insert(("-env".into(), knob.to_string()));
    }
    let unexplained: Vec<_> = found.difference(&allowed).collect();
    assert!(
        unexplained.is_empty(),
        "control-plane differences from Compose with no reason: {unexplained:#?} ({NOT_ON_OWNED})"
    );
    let stale: Vec<_> = allowed.iter().filter(|a| !found.contains(*a)).collect();
    assert!(
        stale.is_empty(),
        "listed control-plane differences that no longer occur: {stale:?}"
    );
}

/// Revision 3's healthcheck is the Compose definition's, in exec form: the image contract
/// pins `curl`, not a shell.
#[test]
fn the_control_planes_own_healthcheck_is_the_compose_definitions() {
    let (_, spec) = control_plane_at(3);
    let check = spec.healthcheck.expect("revision 3 carries a healthcheck");
    let compose = &deploy("docker-compose.yml")["services"]["quasar-control-plane"]["healthcheck"];
    let seconds = |key: &str| -> u64 {
        let value = compose[key].as_str().unwrap();
        value
            .strip_suffix('s')
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{key}: {value}"))
    };
    assert_eq!(check.test[0], "CMD");
    assert_eq!(
        strings(&compose["test"], &BTreeMap::new()),
        [
            "CMD-SHELL".to_string(),
            format!("{} || exit 1", check.test[1..].join(" "))
        ]
    );
    assert_eq!(
        (
            check.interval_s,
            check.timeout_s,
            check.start_period_s,
            u64::from(check.retries)
        ),
        (
            seconds("interval"),
            seconds("timeout"),
            seconds("start_period"),
            compose["retries"].as_u64().unwrap()
        )
    );
}

#[test]
fn the_rendered_node_agent_matches_the_compose_definitions_except_the_listed_differences() {
    let base = deploy("docker-compose.yml");
    let nvidia = deploy("docker-compose.nvidia.yml");
    let image = ImageRef::parse(AGENT_IMAGE).unwrap();
    let secrets = SecretMounts {
        volume: Some(names::NODE_AGENT_SECRETS_VOLUME.into()),
        files: BTreeSet::from([secrets::ENROLLMENT.to_string()]),
    };
    let allowed_for = |vendor: &str| -> BTreeSet<(String, String)> {
        ALLOWED
            .iter()
            .filter(|(_, _, v, _)| *v == "*" || *v == vendor)
            .map(|(k, i, _, _)| (k.to_string(), i.to_string()))
            .collect()
    };
    let mut used = BTreeSet::new();

    for vendor in [
        Some(GpuVendor::Nvidia),
        Some(GpuVendor::Amd),
        Some(GpuVendor::Intel),
        None,
    ] {
        let inputs = inputs(vendor);
        let files = if vendor == Some(GpuVendor::Nvidia) {
            vec![base.clone(), nvidia.clone()]
        } else {
            vec![base.clone()]
        };
        let compose = compose_shape(&files, &dotenv(&inputs));
        let rendered = spec_shape(&render(Role::NodeAgent, 1, &inputs, &image, &secrets).unwrap());
        let found = differences(&compose, &rendered);
        let name = vendor.map_or("none".to_string(), |v| format!("{v:?}").to_lowercase());
        let allowed = allowed_for(&name);
        let unexplained: Vec<_> = found.difference(&allowed).collect();
        assert!(
            unexplained.is_empty(),
            "{vendor:?}: differences from Compose with no reason in ALLOWED: {unexplained:#?}"
        );
        used.extend(found);
    }
    let stale: Vec<_> = allowed_for("*")
        .union(&allowed_for("none"))
        .filter(|a| !used.contains(*a))
        .cloned()
        .collect();
    assert!(
        stale.is_empty(),
        "ALLOWED lists differences that no longer occur: {stale:?}"
    );
}

/// The node-agent recipe revision the console overlay is compared with: the one this tree's
/// agent image declares.
const CONSOLE_REVISION: u32 = 4;

/// `(kind, item, reason)`: how the console additions (RH-07 #395) differ from what
/// `deploy/overlays/docker-compose.console.yml` adds to the Compose service. `-`: the
/// overlay adds it and the recipe does not; `+`: the reverse.
const ALLOWED_CONSOLE: &[(&str, &str, &str)] = &[
    (
        "+env",
        "QUASAR_CONSOLE_ACCESS=1",
        "how the agent tells that its container carries the console additions",
    ),
    (
        "+env",
        "QUASAR_HOST_SOUND=1",
        "the overlay sets no sound fact: a Compose agent sees the host's /dev/snd through the \
         base file's /dev:/host/dev bind; an owned agent has no host /dev, so the actor tells it",
    ),
];

/// What `with` adds to and removes from `without`, per field, as `(kind, item)`.
fn delta(without: &Shape, with: &Shape) -> BTreeSet<(String, String)> {
    let env =
        |s: &Shape| -> BTreeSet<String> { s.env.iter().map(|(k, v)| format!("{k}={v}")).collect() };
    let mut out = BTreeSet::new();
    for (kind, a, b) in [
        ("cap", &without.cap_add, &with.cap_add),
        ("bind", &without.binds, &with.binds),
        ("device", &without.devices, &with.devices),
        (
            "rule",
            &without.device_cgroup_rules,
            &with.device_cgroup_rules,
        ),
        ("env", &env(without), &env(with)),
        ("port", &without.ports, &with.ports),
    ] {
        for x in b.difference(a) {
            out.insert((format!("add {kind}"), x.clone()));
        }
        for x in a.difference(b) {
            out.insert((format!("drop {kind}"), x.clone()));
        }
    }
    out
}

/// The console additions compared as additions: the overlay's to the Compose service, the
/// recipe's to the current revision (4) without console mode. Revision 3's own
/// differences from Compose (RH-07 #402) are not the console's, so the base shapes are not
/// compared here.
#[test]
fn the_console_additions_match_the_console_overlay_except_the_listed_differences() {
    let base = deploy("docker-compose.yml");
    let nvidia = deploy("docker-compose.nvidia.yml");
    let console = deploy("overlays/docker-compose.console.yml");
    let image = ImageRef::parse(AGENT_IMAGE).unwrap();
    let secrets = SecretMounts {
        volume: Some(names::NODE_AGENT_SECRETS_VOLUME.into()),
        files: BTreeSet::from([secrets::ENROLLMENT.to_string()]),
    };
    let allowed: BTreeSet<(String, String)> = ALLOWED_CONSOLE
        .iter()
        .map(|(k, i, _)| (k.to_string(), i.to_string()))
        .collect();
    for vendor in [Some(GpuVendor::Nvidia), Some(GpuVendor::Amd)] {
        let plain = inputs(vendor);
        let mut on = plain.clone();
        on.console = true;
        // The overlay grants the console VT and says the host has udev's database
        // unconditionally; the recipe only on a host that has them.
        on.devices.sound = true;
        // What the actor writes when console mode is turned on (revision 4).
        on.devices.host_sound = Some(true);
        on.devices.console_vt = true;
        on.devices.udev_data = Some(true);
        let mut files = vec![base.clone()];
        if vendor == Some(GpuVendor::Nvidia) {
            files.push(nvidia.clone());
        }
        let compose_plain = compose_shape(&files, &dotenv(&plain));
        files.push(console.clone());
        let compose_console = compose_shape(&files, &dotenv(&on));
        let overlay = delta(&compose_plain, &compose_console);
        let recipe = delta(
            &spec_shape(
                &render(Role::NodeAgent, CONSOLE_REVISION, &plain, &image, &secrets).unwrap(),
            ),
            &spec_shape(&render(Role::NodeAgent, CONSOLE_REVISION, &on, &image, &secrets).unwrap()),
        );
        let mut found = BTreeSet::new();
        for (kind, item) in overlay.difference(&recipe) {
            found.insert((
                format!("-{}", kind.trim_start_matches("add ")),
                item.clone(),
            ));
        }
        for (kind, item) in recipe.difference(&overlay) {
            found.insert((
                format!("+{}", kind.trim_start_matches("add ")),
                item.clone(),
            ));
        }
        assert!(
            found.iter().all(|(k, _)| !k.contains("drop")),
            "{vendor:?}: console mode takes something away: {found:?}"
        );
        let unexplained: Vec<_> = found.difference(&allowed).collect();
        assert!(
            unexplained.is_empty(),
            "{vendor:?}: console differences from the overlay with no reason: {unexplained:#?}"
        );
        let stale: Vec<_> = allowed.difference(&found).collect();
        assert!(
            stale.is_empty(),
            "{vendor:?}: listed console differences that no longer occur: {stale:?}"
        );
    }
}
