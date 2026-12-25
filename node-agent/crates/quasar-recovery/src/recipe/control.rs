//! The recipes of a combined or control-only machine (#361): Postgres, the control plane,
//! and what a combined host's own node agent adds to the GPU-host shape.
//!
//! What they carry is what `deploy/docker-compose.yml` gives `quasar-postgres` and
//! `quasar-control-plane`, with the owned-install differences listed in
//! `tests/recipe_compose_parity.rs`: secrets arrive as read-only files (D5), the Go
//! updater's volume is replaced by the control socket, and the static enrollment token is
//! replaced by the machine's single-use local token.

use std::collections::BTreeMap;

use super::{
    bind, names, paths, safe_host_path, secrets, ContainerSpec, ControlInputs, DatabaseInputs,
    Healthcheck, ImageRef, Inputs, PublishedPort, RenderError, RestartPolicy, SecretMounts,
    ENROLLMENT_TOKEN_FILE_ENV,
};

/// The Postgres image carries no `org.quasar.recipe` label, so its revision is this actor's.
pub const POSTGRES_REVISION: u32 = 1;

/// The Postgres a combined or control-only machine gets when the operator names none: the
/// `postgres:16-alpine` index as validated for this release. Quasar creates it once and
/// never updates it (#352 R1); `QUASAR_POSTGRES_IMAGE` pins another.
pub const DEFAULT_POSTGRES_IMAGE: &str =
    "docker.io/library/postgres@sha256:721873c34ceb9f8d8fc265984940dc982404c105f19ad51be9fdc5970a6080ea";

/// The database and role a Quasar-owned Postgres is created with.
pub const OWNED_DATABASE: &str = "quasar";
pub const OWNED_DATABASE_USER: &str = "quasar";

/// The control plane's environment names this recipe sets (`docs/configuration.md`).
pub mod env {
    pub const CONTROL_SOCKET: &str = "QUASAR_RECOVERY_CONTROL_SOCKET";
    pub const DATABASE_PASSWORD_FILE: &str = "QUASAR_DATABASE_PASSWORD_FILE";
    pub const SECRET_KEY_FILE: &str = "QUASAR_SECRET_KEY_FILE";
    pub const LOCAL_ENROLLMENT_FILE: &str = "QUASAR_LOCAL_ENROLLMENT_FILE";
    pub const LOCAL_ENROLLMENT_NODE_NAME: &str = "QUASAR_LOCAL_ENROLLMENT_NODE_NAME";
}

const SSL_MODES: &[&str] = &[
    "disable",
    "allow",
    "prefer",
    "require",
    "verify-ca",
    "verify-full",
];

fn host_like(what: &str, value: &str) -> Result<(), RenderError> {
    let ok = !value.is_empty()
        && value.len() <= 253
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    if ok {
        Ok(())
    } else {
        Err(RenderError::Invalid(format!(
            "{what} {value:?} must be a host name or an address"
        )))
    }
}

fn word(what: &str, value: &str) -> Result<(), RenderError> {
    let ok = !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(RenderError::Invalid(format!(
            "{what} {value:?} must be letters, digits, `_`, `-` and `.`"
        )))
    }
}

pub(super) fn validate(control: &ControlInputs) -> Result<(), RenderError> {
    if control.http_port == 0 || control.tls_port == 0 || control.http_port == control.tls_port {
        return Err(RenderError::Invalid(format!(
            "the control plane's ports must be two different non-zero ports (got {} and {})",
            control.http_port, control.tls_port
        )));
    }
    if let Some(host) = &control.public_host {
        host_like("the public host", host)?;
    }
    if let Some(proxies) = &control.trusted_proxies {
        trusted_proxies(proxies)?;
    }
    if let Some(age) = &control.hsts_max_age {
        hsts_max_age(age)?;
    }
    if let Some(switch) = &control.play_document {
        play_document(switch)?;
    }
    if let Some(secs) = &control.agent_register_timeout_s {
        agent_register_timeout_s(secs)?;
    }
    if let Some(hosts) = &control.tls_hosts {
        for host in hosts.split(',').map(str::trim).filter(|h| !h.is_empty()) {
            host_like("a TLS host", host)?;
        }
    }
    if let DatabaseInputs::External {
        host,
        port,
        user,
        name,
        sslmode,
        ..
    } = &control.database
    {
        host_like("the database host", host)?;
        if *port == 0 {
            return Err(RenderError::Invalid(
                "the database port must not be 0".into(),
            ));
        }
        word("the database user", user)?;
        word("the database name", name)?;
        if !SSL_MODES.contains(&sslmode.as_str()) {
            return Err(RenderError::Invalid(format!(
                "the database sslmode {sslmode:?} is not one of {}",
                SSL_MODES.join(", ")
            )));
        }
    }
    Ok(())
}

/// The first control-plane revision that renders `QUASAR_HSTS_MAX_AGE`.
pub const HSTS_REVISION: u32 = 4;

/// The first control-plane revision that renders `QUASAR_PLAY_DOCUMENT`.
pub const PLAY_DOCUMENT_REVISION: u32 = 5;

/// The first control-plane revision that renders `QUASAR_AGENT_REGISTER_TIMEOUT_S`.
pub const AGENT_REGISTER_TIMEOUT_REVISION: u32 = 6;

/// Why an input the operator set (and `asked` for now) cannot be applied to a control plane
/// of `revision`. Asked where the operator sets it (the install, a reconfigure), never in
/// `render`.
pub fn needs_newer_image(
    control: &ControlInputs,
    revision: u32,
    asked: impl Fn(&str) -> bool,
) -> Option<String> {
    [
        (
            "QUASAR_HSTS_MAX_AGE",
            HSTS_REVISION,
            control.hsts_max_age.is_some(),
        ),
        (
            "QUASAR_PLAY_DOCUMENT",
            PLAY_DOCUMENT_REVISION,
            control.play_document.is_some(),
        ),
        (
            "QUASAR_AGENT_REGISTER_TIMEOUT_S",
            AGENT_REGISTER_TIMEOUT_REVISION,
            control.agent_register_timeout_s.is_some(),
        ),
    ]
    .into_iter()
    .find(|(var, needs, set)| *set && revision < *needs && asked(var))
    .map(|(var, needs, _)| {
        format!(
            "{var} needs a control-plane image of recipe revision {needs} or later; this one is revision {revision}"
        )
    })
}

/// The control plane's rules for `QUASAR_PLAY_DOCUMENT` (`internal/config` `envBool`, Go's
/// `strconv.ParseBool`).
pub fn play_document(raw: &str) -> Result<bool, RenderError> {
    match raw.trim() {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => Err(RenderError::Invalid(format!(
            "QUASAR_PLAY_DOCUMENT {raw:?} must be a boolean (1/0, true/false)"
        ))),
    }
}

/// The control plane's bounds for `QUASAR_AGENT_REGISTER_TIMEOUT_S` (`internal/config`):
/// whole seconds, 5 to 30. The control plane warns and uses 5 on anything else; the actor
/// refuses it, so the operator learns at once.
pub fn agent_register_timeout_s(raw: &str) -> Result<u32, RenderError> {
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (5..=30).contains(n))
        .ok_or_else(|| {
            RenderError::Invalid(format!(
                "QUASAR_AGENT_REGISTER_TIMEOUT_S {raw:?} must be whole seconds, 5 to 30"
            ))
        })
}

/// The control plane's rules for `QUASAR_HSTS_MAX_AGE` (`internal/config` `envInt32`):
/// whole seconds, 0 to 2147483647.
pub fn hsts_max_age(raw: &str) -> Result<u32, RenderError> {
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| *n <= i32::MAX as u32)
        .ok_or_else(|| {
            RenderError::Invalid(format!(
                "QUASAR_HSTS_MAX_AGE {raw:?} must be a whole number of seconds, 0 to {}",
                i32::MAX
            ))
        })
}

/// The control plane's rules for `QUASAR_TRUSTED_PROXIES` (`internal/config` `envCIDRs`):
/// comma-separated CIDRs or bare addresses, and never a /0, which would let every caller
/// choose its own rate-limit key (#438).
pub fn trusted_proxies(raw: &str) -> Result<(), RenderError> {
    for field in raw.split(',').map(str::trim).filter(|f| !f.is_empty()) {
        let bad = |why: &str| {
            RenderError::Invalid(format!("QUASAR_TRUSTED_PROXIES entry {field:?}: {why}"))
        };
        let (addr, prefix) = match field.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (field, None),
        };
        let ip: std::net::IpAddr = addr.parse().map_err(|_| {
            bad("each entry must be a CIDR (172.18.0.0/16, fd00::/8) or a bare IP address")
        })?;
        if let Some(p) = prefix {
            let bits = if ip.is_ipv4() { 32 } else { 128 };
            // Digits only, as Go's net.ParseCIDR: u32's parser also takes a leading '+'.
            let n: u32 = Some(p)
                .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|p| p.parse().ok())
                .filter(|n| *n <= bits)
                .ok_or_else(|| bad("the prefix length is not valid for this address"))?;
            if n == 0 {
                return Err(bad(
                    "a /0 trusts every address there is, which disables the rate limiters entirely; name the proxy's own network instead",
                ));
            }
        }
    }
    Ok(())
}

fn control(inputs: &Inputs) -> Result<(&ControlInputs, &str), RenderError> {
    match (&inputs.control, &inputs.socket_dir) {
        (Some(control), Some(dir)) => Ok((control, dir)),
        _ => Err(RenderError::Invalid(
            "this machine runs no control plane (no control inputs)".into(),
        )),
    }
}

fn socket_subdir(dir: &str, sub: &str) -> Result<String, RenderError> {
    let path = format!("{}/{sub}", dir.trim_end_matches('/'));
    safe_host_path("the socket directory", &path)?;
    Ok(path)
}

fn secret_path(name: &str) -> String {
    format!("{}/{name}", paths::SECRETS_DIR)
}

/// Postgres, revision 1: `quasar-postgres` of `deploy/docker-compose.yml`, its password
/// from a file.
pub(super) fn postgres_r1(
    inputs: &Inputs,
    image: &ImageRef,
    secrets: &SecretMounts,
) -> Result<ContainerSpec, RenderError> {
    let (control, _) = control(inputs)?;
    if control.database != DatabaseInputs::Owned {
        return Err(RenderError::Invalid(
            "an external database gets no Quasar-owned Postgres".into(),
        ));
    }
    if !secrets.files.contains(secrets::DATABASE_PASSWORD) {
        return Err(RenderError::Invalid(
            "Postgres needs its password file".into(),
        ));
    }
    let volume = secrets
        .volume
        .clone()
        .unwrap_or_else(|| names::POSTGRES_SECRETS_VOLUME.into());
    Ok(ContainerSpec {
        name: names::POSTGRES.into(),
        image: image.reference(),
        entrypoint: None,
        cmd: None,
        env: BTreeMap::from([
            ("POSTGRES_DB".to_string(), OWNED_DATABASE.to_string()),
            ("POSTGRES_USER".into(), OWNED_DATABASE_USER.into()),
            (
                "POSTGRES_PASSWORD_FILE".into(),
                secret_path(secrets::DATABASE_PASSWORD),
            ),
        ]),
        labels: BTreeMap::new(),
        network_mode: Some(names::PLATFORM_NETWORK.into()),
        binds: vec![
            bind(&volume, paths::SECRETS_DIR, true),
            bind(names::POSTGRES_DATA_VOLUME, paths::POSTGRES_DATA_DIR, false),
        ],
        devices: Vec::new(),
        device_cgroup_rules: Vec::new(),
        gpus: Vec::new(),
        cap_add: Vec::new(),
        security_opt: Vec::new(),
        init: false,
        restart: RestartPolicy::UnlessStopped,
        ports: Vec::new(),
        healthcheck: Some(Healthcheck {
            test: vec![
                "CMD-SHELL".into(),
                format!("pg_isready -U {OWNED_DATABASE_USER} -d {OWNED_DATABASE}"),
            ],
            interval_s: 5,
            timeout_s: 3,
            retries: 12,
            start_period_s: 0,
        }),
    })
}

/// The control plane, revision 1: `quasar-control-plane` of `deploy/docker-compose.yml`
/// with its database password and secret key as files, the control socket in place of the
/// updater's volume, and, on a combined host, the local enrollment token. Revision 2 (#365)
/// changes Add host's images only: `QUASAR_ENROLL_*` carry just the operator's overrides and
/// the install-time images move to `QUASAR_ENROLL_FALLBACK_*`, below the installed
/// release's. Revision 1 gives an override, else the install-time image, as before.
/// Revision 3 (#543) carries the healthcheck a control plane must pass to be verified:
/// Podman keeps none from an OCI image, so one left to the image never reports there.
/// Revision 4 (#874) passes `QUASAR_HSTS_MAX_AGE` (empty unless the operator set it); earlier
/// revisions ignore it. Revision 5 (#1768) does the same for `QUASAR_PLAY_DOCUMENT`, and
/// revision 6 (#674) for `QUASAR_AGENT_REGISTER_TIMEOUT_S`.
pub(super) fn control_plane(
    revision: u32,
    inputs: &Inputs,
    image: &ImageRef,
    secrets: &SecretMounts,
) -> Result<ContainerSpec, RenderError> {
    let (control, socket_dir) = control(inputs)?;
    for needed in [secrets::DATABASE_PASSWORD, secrets::SECRET_KEY] {
        if !secrets.files.contains(needed) {
            return Err(RenderError::Invalid(format!(
                "the control plane needs its {needed} file"
            )));
        }
    }
    let volume = secrets
        .volume
        .clone()
        .unwrap_or_else(|| names::CONTROL_PLANE_SECRETS_VOLUME.into());
    let public_host = control.public_host.clone().unwrap_or_default();
    let (db_host, db_port, db_user, db_name, sslmode) = match &control.database {
        DatabaseInputs::Owned => (
            names::POSTGRES.to_string(),
            5432,
            OWNED_DATABASE_USER.to_string(),
            OWNED_DATABASE.to_string(),
            "disable".to_string(),
        ),
        DatabaseInputs::External {
            host,
            port,
            user,
            name,
            sslmode,
            ..
        } => (
            host.clone(),
            *port,
            user.clone(),
            name.clone(),
            sslmode.clone(),
        ),
    };
    let mut env: BTreeMap<String, String> = [
        ("LISTEN_ADDR", ":8080".to_string()),
        ("QUASAR_TLS", "auto".into()),
        ("QUASAR_TLS_ADDR", ":8443".into()),
        // Browser routes on plain HTTP redirect to this external HTTPS port; agent
        // enrollment and /health stay on HTTP.
        ("QUASAR_TLS_REDIRECT_PORT", control.tls_port.to_string()),
        ("QUASAR_HTTP_REDIRECT", "auto".into()),
        (
            "QUASAR_TLS_HOSTS",
            control.tls_hosts.clone().unwrap_or_default(),
        ),
        ("QUASAR_PUBLIC_HOST", public_host),
        ("QUASAR_DATABASE_HOST", db_host),
        ("QUASAR_DATABASE_PORT", db_port.to_string()),
        ("QUASAR_DATABASE_USER", db_user),
        ("QUASAR_DATABASE_NAME", db_name),
        ("QUASAR_DATABASE_SSLMODE", sslmode),
        (
            env::DATABASE_PASSWORD_FILE,
            secret_path(secrets::DATABASE_PASSWORD),
        ),
        (env::SECRET_KEY_FILE, secret_path(secrets::SECRET_KEY)),
        (env::CONTROL_SOCKET, paths::CONTROL_PLANE_SOCKET.into()),
        (
            "QUASAR_UPDATER_ALLOWED_NAMESPACES",
            inputs.trust.allowed_namespaces.clone().unwrap_or_default(),
        ),
        (
            "QUASAR_PLATFORM_INSECURE_REGISTRIES",
            inputs.trust.insecure_registries.clone().unwrap_or_default(),
        ),
        (
            "QUASAR_TRUSTED_PROXIES",
            control.trusted_proxies.clone().unwrap_or_default(),
        ),
        // Refuses the dev-only agent-auth mint at boot; the recipe never sets it.
        ("QUASAR_ENV", "production".into()),
        ("QUASAR_MACHINE_ROLE", control.machine_role.as_str().into()),
        ("QUASAR_MACHINE_NODE_NAME", inputs.node_name.clone()),
        ("LOG_LEVEL", "info".into()),
        ("AUTH_TOKEN_TTL", "24h".into()),
        ("QUASAR_PPROF_ADDR", "127.0.0.1:6060".into()),
        ("GOMEMLIMIT", "1GiB".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    // An older revision ignores the input: it must render any machine state a newer one
    // accepted, or a restore back to it fails after it has stopped everything (ADR 0008).
    if revision >= HSTS_REVISION {
        let age = control.hsts_max_age.as_deref().map(hsts_max_age);
        env.insert(
            "QUASAR_HSTS_MAX_AGE".into(),
            age.transpose()?.map(|n| n.to_string()).unwrap_or_default(),
        );
    }
    if revision >= PLAY_DOCUMENT_REVISION {
        let switch = control.play_document.as_deref().map(play_document);
        env.insert(
            "QUASAR_PLAY_DOCUMENT".into(),
            switch
                .transpose()?
                .map(|b| b.to_string())
                .unwrap_or_default(),
        );
    }
    if revision >= AGENT_REGISTER_TIMEOUT_REVISION {
        let secs = control
            .agent_register_timeout_s
            .as_deref()
            .map(agent_register_timeout_s);
        env.insert(
            "QUASAR_AGENT_REGISTER_TIMEOUT_S".into(),
            secs.transpose()?.map(|n| n.to_string()).unwrap_or_default(),
        );
    }
    let reference = |i: Option<&ImageRef>| i.map(ImageRef::reference).unwrap_or_default();
    let e = &inputs.enroll;
    if revision >= 2 {
        env.insert(
            "QUASAR_ENROLL_SEED_IMAGE".into(),
            reference(e.seed_override.as_ref()),
        );
        env.insert(
            "QUASAR_ENROLL_AGENT_IMAGE".into(),
            reference(e.agent_override.as_ref()),
        );
        env.insert(
            "QUASAR_ENROLL_FALLBACK_SEED_IMAGE".into(),
            reference(e.seed.as_ref()),
        );
        env.insert(
            "QUASAR_ENROLL_FALLBACK_AGENT_IMAGE".into(),
            reference(e.agent.as_ref()),
        );
    } else {
        env.insert(
            "QUASAR_ENROLL_SEED_IMAGE".into(),
            reference(e.seed_override.as_ref().or(e.seed.as_ref())),
        );
        env.insert(
            "QUASAR_ENROLL_AGENT_IMAGE".into(),
            reference(e.agent_override.as_ref().or(e.agent.as_ref())),
        );
    }
    if !inputs.home_root.is_empty() {
        env.insert("QUASAR_HOME_ROOT".into(), inputs.home_root.clone());
    }
    if secrets.files.contains(secrets::LOCAL_ENROLLMENT) {
        env.insert(
            env::LOCAL_ENROLLMENT_FILE.into(),
            secret_path(secrets::LOCAL_ENROLLMENT),
        );
        env.insert(
            env::LOCAL_ENROLLMENT_NODE_NAME.into(),
            inputs.node_name.clone(),
        );
    }
    let mut binds = vec![
        bind(
            &socket_subdir(socket_dir, paths::CONTROL_SOCKET_SUBDIR)?,
            paths::CONTROL_PLANE_SOCKET_DIR,
            true,
        ),
        bind(&volume, paths::SECRETS_DIR, true),
        bind(names::CONTROL_DATA_VOLUME, paths::CONTROL_DATA_DIR, false),
    ];
    binds.sort_by(|a, b| a.target.cmp(&b.target));
    Ok(ContainerSpec {
        name: names::CONTROL_PLANE.into(),
        image: image.reference(),
        entrypoint: None,
        cmd: None,
        env,
        labels: BTreeMap::new(),
        network_mode: Some(names::PLATFORM_NETWORK.into()),
        binds,
        devices: Vec::new(),
        device_cgroup_rules: Vec::new(),
        gpus: Vec::new(),
        cap_add: Vec::new(),
        security_opt: Vec::new(),
        init: false,
        restart: RestartPolicy::UnlessStopped,
        ports: vec![
            PublishedPort {
                container_port: 8080,
                host_port: control.http_port,
                host_ip: None,
            },
            PublishedPort {
                container_port: 8443,
                host_port: control.tls_port,
                host_ip: None,
            },
        ],
        healthcheck: (revision >= 3).then(healthcheck),
    })
}

/// `quasar-control-plane`'s check in `deploy/docker-compose.yml`, in exec form: the image
/// contract pins `curl`, not a shell. `/health` also reaches the database. Guarded by
/// `the_control_planes_own_healthcheck_is_the_compose_definitions`.
fn healthcheck() -> Healthcheck {
    Healthcheck {
        test: [
            "CMD",
            "curl",
            "-fsS",
            "-o",
            "/dev/null",
            "http://localhost:8080/health",
        ]
        .map(String::from)
        .to_vec(),
        interval_s: 10,
        timeout_s: 5,
        retries: 6,
        start_period_s: 15,
    }
}

/// A combined host's own agent, from revision 2: it reaches the control plane on this
/// machine's loopback (a published port; plaintext never leaves the host, which the agent
/// allows for loopback only), enrolls with the local token, and is given only the agent
/// subdirectory of the socket volume.
pub(super) fn local_agent(
    spec: &mut ContainerSpec,
    inputs: &Inputs,
    secrets: &SecretMounts,
) -> Result<(), RenderError> {
    let (control, socket_dir) = control(inputs)?;
    spec.env.insert(
        "CONTROL_PLANE_URL".into(),
        format!("ws://127.0.0.1:{}", control.http_port),
    );
    if secrets.files.contains(secrets::LOCAL_ENROLLMENT) {
        spec.env.insert(
            ENROLLMENT_TOKEN_FILE_ENV.into(),
            secret_path(secrets::LOCAL_ENROLLMENT),
        );
    }
    let agent_dir = socket_subdir(socket_dir, paths::AGENT_SOCKET_SUBDIR)?;
    let socket = spec
        .binds
        .iter_mut()
        .find(|b| b.source == names::AGENT_SOCKET_VOLUME)
        .ok_or_else(|| RenderError::Invalid("the agent recipe mounts no agent socket".into()))?;
    socket.source = agent_dir;
    Ok(())
}
