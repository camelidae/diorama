//! Kubernetes Pod Security Admission (`pod-security.kubernetes.io/{enforce,warn,audit}`).
//!
//! Enforces the `privileged`, `baseline`, and `restricted` Pod Security Standards
//! on Pod creation and updates, and evaluates `warn` / `audit` policies for Pods
//! and Pod-template workloads.

use serde_json::{Value, json};

use crate::error::ApiserverError;

pub const ENFORCE_LABEL: &str = "pod-security.kubernetes.io/enforce";
pub const ENFORCE_VERSION_LABEL: &str = "pod-security.kubernetes.io/enforce-version";
pub const WARN_LABEL: &str = "pod-security.kubernetes.io/warn";
pub const WARN_VERSION_LABEL: &str = "pod-security.kubernetes.io/warn-version";
pub const AUDIT_LABEL: &str = "pod-security.kubernetes.io/audit";
pub const AUDIT_VERSION_LABEL: &str = "pod-security.kubernetes.io/audit-version";

const ALLOWED_BASELINE_CAPABILITIES: &[&str] = &[
    "AUDIT_WRITE",
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "MKNOD",
    "NET_BIND_SERVICE",
    "NET_RAW",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_CHROOT",
];

const ALLOWED_SAFE_SYSCTLS: &[&str] = &[
    "kernel.shm_rmid_forced",
    "net.ipv4.ip_local_port_range",
    "net.ipv4.ip_unprivileged_port_start",
    "net.ipv4.tcp_syncookies",
    "net.ipv4.ping_group_range",
    "net.ipv4.ip_local_reserved_ports",
    "net.ipv4.tcp_keepalive_time",
    "net.ipv4.tcp_fin_timeout",
    "net.ipv4.tcp_keepalive_intvl",
    "net.ipv4.tcp_keepalive_probes",
];

const ALLOWED_RESTRICTED_VOLUMES: &[&str] = &[
    "configMap",
    "csi",
    "downwardAPI",
    "emptyDir",
    "ephemeral",
    "persistentVolumeClaim",
    "projected",
    "secret",
];

const ALLOWED_SELINUX_TYPES: &[&str] = &[
    "",
    "container_t",
    "container_init_t",
    "container_kvm_t",
    "container_engine_t",
];

/// Pod Security Standard profile level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PodSecurityLevel {
    Privileged,
    Baseline,
    Restricted,
}

impl PodSecurityLevel {
    /// Parses a Pod Security Standard level name.
    pub fn parse(value: &str) -> Result<Self, ApiserverError> {
        match value {
            "privileged" => Ok(Self::Privileged),
            "baseline" => Ok(Self::Baseline),
            "restricted" => Ok(Self::Restricted),
            other => Err(ApiserverError::AdmissionDenied {
                reason: format!("invalid PodSecurity level '{other}'"),
            }),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Privileged => "privileged",
            Self::Baseline => "baseline",
            Self::Restricted => "restricted",
        }
    }
}

/// Resolved Pod Security policy for a namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespacePodSecurityPolicy {
    pub enforce: PodSecurityLevel,
    pub enforce_version: String,
    pub warn: Option<(PodSecurityLevel, String)>,
    pub audit: Option<(PodSecurityLevel, String)>,
}

impl Default for NamespacePodSecurityPolicy {
    fn default() -> Self {
        Self {
            enforce: PodSecurityLevel::Privileged,
            enforce_version: "latest".to_string(),
            warn: None,
            audit: None,
        }
    }
}

impl NamespacePodSecurityPolicy {
    /// Parses `pod-security.kubernetes.io/{enforce,warn,audit}` labels from a namespace.
    pub fn from_labels(labels: Option<&Value>) -> Result<Self, ApiserverError> {
        let Some(map) = labels.and_then(Value::as_object) else {
            return Ok(Self::default());
        };
        let enforce = match map.get(ENFORCE_LABEL).and_then(Value::as_str) {
            Some(v) => PodSecurityLevel::parse(v)?,
            None => PodSecurityLevel::Privileged,
        };
        let enforce_version = map
            .get(ENFORCE_VERSION_LABEL)
            .and_then(Value::as_str)
            .unwrap_or("latest")
            .to_string();

        let warn = match map.get(WARN_LABEL).and_then(Value::as_str) {
            Some(v) => {
                let level = PodSecurityLevel::parse(v)?;
                let ver = map
                    .get(WARN_VERSION_LABEL)
                    .and_then(Value::as_str)
                    .unwrap_or("latest")
                    .to_string();
                Some((level, ver))
            },
            None => None,
        };

        let audit = match map.get(AUDIT_LABEL).and_then(Value::as_str) {
            Some(v) => {
                let level = PodSecurityLevel::parse(v)?;
                let ver = map
                    .get(AUDIT_VERSION_LABEL)
                    .and_then(Value::as_str)
                    .unwrap_or("latest")
                    .to_string();
                Some((level, ver))
            },
            None => None,
        };

        Ok(Self {
            enforce,
            enforce_version,
            warn,
            audit,
        })
    }
}

/// Outcome of evaluating a Pod against a namespace's Pod Security policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodSecurityEvaluation {
    pub enforce_violations: Vec<String>,
    pub warn_header: Option<String>,
    pub audit_violations: Vec<String>,
}

/// Evaluates a Pod against `policy` and the server-wide `allow_privileged` setting.
#[must_use]
pub fn evaluate_pod_security(
    pod: &Value,
    policy: &NamespacePodSecurityPolicy,
    allow_privileged: bool,
) -> PodSecurityEvaluation {
    let mut enforce_violations = check_profile(pod, policy.enforce);
    if !allow_privileged && policy.enforce == PodSecurityLevel::Privileged {
        check_privileged_containers(pod, &mut enforce_violations);
    }

    let warn_header = if enforce_violations.is_empty() {
        policy.warn.as_ref().and_then(|(level, version)| {
            let violations = check_profile(pod, *level);
            if violations.is_empty() {
                None
            } else {
                Some(format_warning_header(*level, version, &violations))
            }
        })
    } else {
        None
    };

    let audit_violations = policy
        .audit
        .as_ref()
        .map(|(level, _)| check_profile(pod, *level))
        .unwrap_or_default();

    PodSecurityEvaluation {
        enforce_violations,
        warn_header,
        audit_violations,
    }
}

/// Formats an HTTP `Warning` header value matching Kubernetes Pod Security Admission.
#[must_use]
pub fn format_warning_header(
    level: PodSecurityLevel,
    version: &str,
    violations: &[String],
) -> String {
    let joined = violations.join("; ");
    let escaped = joined.replace('"', "'");
    format!(
        "299 - \"would violate PodSecurity \\\"{}:{version}\\\": {escaped}\"",
        level.as_str()
    )
}

/// Formats a denial reason for `ApiserverError::AdmissionDenied`.
#[must_use]
pub fn format_enforce_denial(
    pod_name: &str,
    policy: &NamespacePodSecurityPolicy,
    violations: &[String],
) -> String {
    format!(
        "pods \"{pod_name}\" is forbidden: violates PodSecurity \"{}:{}\": {}",
        policy.enforce.as_str(),
        policy.enforce_version,
        violations.join("; ")
    )
}

/// Checks a Pod against the given [`PodSecurityLevel`] and returns all violation strings.
#[must_use]
pub fn check_profile(pod: &Value, level: PodSecurityLevel) -> Vec<String> {
    if level == PodSecurityLevel::Privileged {
        return Vec::new();
    }
    let mut violations = Vec::new();
    check_baseline_profile(pod, &mut violations);
    if level == PodSecurityLevel::Restricted {
        check_restricted_profile(pod, &mut violations);
    }
    violations
}

/// Extracts a synthetic Pod object from a workload resource's `PodTemplate`, if applicable.
#[must_use]
pub fn extract_pod_template(group: &str, resource: &str, doc: &Value) -> Option<Value> {
    let template = match (group, resource) {
        ("", "replicationcontrollers")
        | ("apps", "deployments" | "replicasets" | "statefulsets" | "daemonsets")
        | ("batch", "jobs") => doc.pointer("/spec/template")?,
        ("batch", "cronjobs") => doc.pointer("/spec/jobTemplate/spec/template")?,
        ("", "podtemplates") => doc.get("template")?,
        _ => return None,
    };
    let spec = template.get("spec")?.clone();
    let metadata = template
        .get("metadata")
        .cloned()
        .unwrap_or_else(|| json!({}));
    Some(json!({
        "metadata": metadata,
        "spec": spec,
    }))
}

fn check_baseline_profile(pod: &Value, violations: &mut Vec<String>) {
    check_host_process(pod, violations);
    check_host_namespaces(pod, violations);
    check_privileged_containers(pod, violations);
    check_baseline_capabilities(pod, violations);
    check_host_path_volumes(pod, violations);
    check_host_ports(pod, violations);
    check_apparmor(pod, violations);
    check_selinux(pod, violations);
    check_proc_mount(pod, violations);
    check_baseline_seccomp(pod, violations);
    check_sysctls(pod, violations);
}

fn check_restricted_profile(pod: &Value, violations: &mut Vec<String>) {
    check_restricted_volumes(pod, violations);
    check_restricted_privilege_escalation(pod, violations);
    check_restricted_run_as_non_root(pod, violations);
    check_restricted_run_as_user(pod, violations);
    check_restricted_seccomp(pod, violations);
    check_restricted_capabilities(pod, violations);
}

struct ContainerEntry<'a> {
    name: &'a str,
    value: &'a Value,
}

fn all_containers(pod: &Value) -> Vec<ContainerEntry<'_>> {
    let mut out = Vec::new();
    for field in ["containers", "initContainers", "ephemeralContainers"] {
        if let Some(arr) = pod
            .pointer(&format!("/spec/{field}"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("<unnamed>");
                out.push(ContainerEntry { name, value: item });
            }
        }
    }
    out
}

fn is_windows_pod(pod: &Value) -> bool {
    pod.pointer("/spec/os/name")
        .and_then(Value::as_str)
        .is_some_and(|os| os.eq_ignore_ascii_case("windows"))
}

fn check_host_process(pod: &Value, violations: &mut Vec<String>) {
    if pod
        .pointer("/spec/securityContext/windowsOptions/hostProcess")
        .and_then(Value::as_bool)
        == Some(true)
    {
        violations.push("hostProcess=true is forbidden".to_string());
    }
    let bad: Vec<&str> = all_containers(pod)
        .into_iter()
        .filter(|c| {
            c.value
                .pointer("/securityContext/windowsOptions/hostProcess")
                .and_then(Value::as_bool)
                == Some(true)
        })
        .map(|c| c.name)
        .collect();
    if !bad.is_empty() {
        violations.push(format!(
            "hostProcess=true is forbidden (containers: {})",
            bad.join(", ")
        ));
    }
}

fn check_host_namespaces(pod: &Value, violations: &mut Vec<String>) {
    let mut bad = Vec::new();
    for field in ["hostNetwork", "hostPID", "hostIPC"] {
        if pod
            .pointer(&format!("/spec/{field}"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            bad.push(format!("spec.{field}=true"));
        }
    }
    if !bad.is_empty() {
        violations.push(format!("host namespaces ({})", bad.join(", ")));
    }
}

fn check_privileged_containers(pod: &Value, violations: &mut Vec<String>) {
    let bad: Vec<&str> = all_containers(pod)
        .into_iter()
        .filter(|c| {
            c.value
                .pointer("/securityContext/privileged")
                .and_then(Value::as_bool)
                == Some(true)
        })
        .map(|c| c.name)
        .collect();
    if !bad.is_empty() {
        violations.push(format!(
            "privileged (containers {} must not set securityContext.privileged=true)",
            bad.join(", ")
        ));
    }
}

fn check_baseline_capabilities(pod: &Value, violations: &mut Vec<String>) {
    let mut bad = Vec::new();
    for c in all_containers(pod) {
        let Some(adds) = c
            .value
            .pointer("/securityContext/capabilities/add")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for cap in adds.iter().filter_map(Value::as_str) {
            if !ALLOWED_BASELINE_CAPABILITIES.contains(&cap) {
                bad.push(format!("container \"{}\" adds {cap}", c.name));
            }
        }
    }
    if !bad.is_empty() {
        violations.push(format!("non-default capabilities ({})", bad.join(", ")));
    }
}

fn check_host_path_volumes(pod: &Value, violations: &mut Vec<String>) {
    let Some(volumes) = pod.pointer("/spec/volumes").and_then(Value::as_array) else {
        return;
    };
    let bad: Vec<&str> = volumes
        .iter()
        .filter(|v| v.get("hostPath").is_some_and(|hp| !hp.is_null()))
        .map(|v| v.get("name").and_then(Value::as_str).unwrap_or("<unnamed>"))
        .collect();
    if !bad.is_empty() {
        violations.push(format!("hostPath volumes (volumes: {})", bad.join(", ")));
    }
}

fn check_host_ports(pod: &Value, violations: &mut Vec<String>) {
    let mut bad = Vec::new();
    for c in all_containers(pod) {
        let Some(ports) = c.value.get("ports").and_then(Value::as_array) else {
            continue;
        };
        for p in ports {
            if let Some(hp) = p.get("hostPort").and_then(Value::as_i64)
                && hp != 0
            {
                bad.push(format!("container \"{}\" uses hostPort={hp}", c.name));
            }
        }
    }
    if !bad.is_empty() {
        violations.push(format!("hostPort ({})", bad.join(", ")));
    }
}

fn check_apparmor(pod: &Value, violations: &mut Vec<String>) {
    let mut bad = Vec::new();
    if let Some(annotations) = pod
        .pointer("/metadata/annotations")
        .and_then(Value::as_object)
    {
        for (k, v) in annotations {
            if k.starts_with("container.apparmor.security.beta.kubernetes.io/")
                && let Some(val) = v.as_str()
                && !is_allowed_apparmor_annotation(val)
            {
                bad.push(format!("{k}={val}"));
            }
        }
    }
    if let Some(t) = pod
        .pointer("/spec/securityContext/appArmorProfile/type")
        .and_then(Value::as_str)
        && !matches!(t, "RuntimeDefault" | "Localhost")
    {
        bad.push(format!("spec.securityContext.appArmorProfile.type={t}"));
    }
    for c in all_containers(pod) {
        if let Some(t) = c
            .value
            .pointer("/securityContext/appArmorProfile/type")
            .and_then(Value::as_str)
            && !matches!(t, "RuntimeDefault" | "Localhost")
        {
            bad.push(format!("container \"{}\" appArmorProfile.type={t}", c.name));
        }
    }
    if !bad.is_empty() {
        violations.push(format!("forbidden AppArmor profile ({})", bad.join(", ")));
    }
}

fn is_allowed_apparmor_annotation(val: &str) -> bool {
    val == "runtime/default" || val.starts_with("localhost/")
}

fn check_selinux_obj(ctx: Option<&Value>, label: &str, bad: &mut Vec<String>) {
    let Some(opts) = ctx.and_then(|v| v.get("seLinuxOptions")) else {
        return;
    };
    if let Some(t) = opts.get("type").and_then(Value::as_str)
        && !ALLOWED_SELINUX_TYPES.contains(&t)
    {
        bad.push(format!("{label}.seLinuxOptions.type={t}"));
    }
    if let Some(u) = opts.get("user").and_then(Value::as_str)
        && !u.is_empty()
    {
        bad.push(format!("{label}.seLinuxOptions.user={u}"));
    }
    if let Some(r) = opts.get("role").and_then(Value::as_str)
        && !r.is_empty()
    {
        bad.push(format!("{label}.seLinuxOptions.role={r}"));
    }
}

fn check_selinux(pod: &Value, violations: &mut Vec<String>) {
    let mut bad = Vec::new();
    check_selinux_obj(
        pod.pointer("/spec/securityContext"),
        "spec.securityContext",
        &mut bad,
    );
    for c in all_containers(pod) {
        check_selinux_obj(
            c.value.get("securityContext"),
            &format!("container \"{}\"", c.name),
            &mut bad,
        );
    }
    if !bad.is_empty() {
        violations.push(format!("forbidden seLinuxOptions ({})", bad.join(", ")));
    }
}

fn check_proc_mount(pod: &Value, violations: &mut Vec<String>) {
    let bad: Vec<&str> = all_containers(pod)
        .into_iter()
        .filter(|c| {
            c.value
                .pointer("/securityContext/procMount")
                .and_then(Value::as_str)
                .is_some_and(|pm| pm != "Default")
        })
        .map(|c| c.name)
        .collect();
    if !bad.is_empty() {
        violations.push(format!(
            "procMount must be Default or unset (containers: {})",
            bad.join(", ")
        ));
    }
}

fn check_baseline_seccomp(pod: &Value, violations: &mut Vec<String>) {
    let mut bad = Vec::new();
    if let Some(t) = pod
        .pointer("/spec/securityContext/seccompProfile/type")
        .and_then(Value::as_str)
        && !matches!(t, "RuntimeDefault" | "Localhost")
    {
        bad.push(format!("spec.securityContext.seccompProfile.type={t}"));
    }
    for c in all_containers(pod) {
        if let Some(t) = c
            .value
            .pointer("/securityContext/seccompProfile/type")
            .and_then(Value::as_str)
            && !matches!(t, "RuntimeDefault" | "Localhost")
        {
            bad.push(format!("container \"{}\" seccompProfile.type={t}", c.name));
        }
    }
    if !bad.is_empty() {
        violations.push(format!("seccompProfile ({})", bad.join(", ")));
    }
}

fn check_sysctls(pod: &Value, violations: &mut Vec<String>) {
    let Some(sysctls) = pod
        .pointer("/spec/securityContext/sysctls")
        .and_then(Value::as_array)
    else {
        return;
    };
    let bad: Vec<&str> = sysctls
        .iter()
        .filter_map(|s| s.get("name").and_then(Value::as_str))
        .filter(|name| !ALLOWED_SAFE_SYSCTLS.contains(name))
        .collect();
    if !bad.is_empty() {
        violations.push(format!("forbidden sysctls ({})", bad.join(", ")));
    }
}

fn check_restricted_volumes(pod: &Value, violations: &mut Vec<String>) {
    let Some(volumes) = pod.pointer("/spec/volumes").and_then(Value::as_array) else {
        return;
    };
    let mut bad = Vec::new();
    for vol in volumes {
        let Some(obj) = vol.as_object() else {
            continue;
        };
        let vol_name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        for (k, v) in obj {
            if k != "name" && !v.is_null() && !ALLOWED_RESTRICTED_VOLUMES.contains(&k.as_str()) {
                bad.push(format!("{vol_name} ({k})"));
            }
        }
    }
    if !bad.is_empty() {
        violations.push(format!("restricted volumes ({})", bad.join(", ")));
    }
}

fn check_restricted_privilege_escalation(pod: &Value, violations: &mut Vec<String>) {
    if is_windows_pod(pod) {
        return;
    }
    let bad: Vec<&str> = all_containers(pod)
        .into_iter()
        .filter(|c| {
            c.value
                .pointer("/securityContext/allowPrivilegeEscalation")
                .and_then(Value::as_bool)
                != Some(false)
        })
        .map(|c| c.name)
        .collect();
    if !bad.is_empty() {
        violations.push(format!(
            "allowPrivilegeEscalation != false (containers {} must set securityContext.allowPrivilegeEscalation=false)",
            bad.join(", ")
        ));
    }
}

fn check_restricted_run_as_non_root(pod: &Value, violations: &mut Vec<String>) {
    let pod_non_root = pod
        .pointer("/spec/securityContext/runAsNonRoot")
        .and_then(Value::as_bool);
    let mut bad = Vec::new();
    for c in all_containers(pod) {
        let c_non_root = c
            .value
            .pointer("/securityContext/runAsNonRoot")
            .and_then(Value::as_bool);
        let ok = match c_non_root {
            Some(true) => true,
            Some(false) => false,
            None => pod_non_root == Some(true),
        };
        if !ok {
            bad.push(c.name);
        }
    }
    if !bad.is_empty() {
        violations.push(format!(
            "runAsNonRoot != true (pod or containers {} must set securityContext.runAsNonRoot=true)",
            bad.join(", ")
        ));
    }
}

fn check_restricted_run_as_user(pod: &Value, violations: &mut Vec<String>) {
    let mut bad = Vec::new();
    if pod
        .pointer("/spec/securityContext/runAsUser")
        .and_then(Value::as_i64)
        == Some(0)
    {
        bad.push("pod".to_string());
    }
    for c in all_containers(pod) {
        if c.value
            .pointer("/securityContext/runAsUser")
            .and_then(Value::as_i64)
            == Some(0)
        {
            bad.push(format!("container \"{}\"", c.name));
        }
    }
    if !bad.is_empty() {
        violations.push(format!("runAsUser=0 is forbidden ({})", bad.join(", ")));
    }
}

fn check_restricted_seccomp(pod: &Value, violations: &mut Vec<String>) {
    if is_windows_pod(pod) {
        return;
    }
    let pod_seccomp = pod
        .pointer("/spec/securityContext/seccompProfile/type")
        .and_then(Value::as_str);
    let pod_ok = matches!(pod_seccomp, Some("RuntimeDefault" | "Localhost"));
    let mut bad = Vec::new();
    for c in all_containers(pod) {
        let c_seccomp = c
            .value
            .pointer("/securityContext/seccompProfile/type")
            .and_then(Value::as_str);
        let ok = match c_seccomp {
            Some("RuntimeDefault" | "Localhost") => true,
            Some(_) => false,
            None => pod_ok,
        };
        if !ok {
            bad.push(c.name);
        }
    }
    if !bad.is_empty() {
        violations.push(format!(
            "seccompProfile (pod or containers {} must set seccompProfile.type to RuntimeDefault or Localhost)",
            bad.join(", ")
        ));
    }
}

fn check_restricted_capabilities(pod: &Value, violations: &mut Vec<String>) {
    if is_windows_pod(pod) {
        return;
    }
    let mut missing_drop_all = Vec::new();
    let mut disallowed_add = Vec::new();
    for c in all_containers(pod) {
        let drops_all = c
            .value
            .pointer("/securityContext/capabilities/drop")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|cap| cap.eq_ignore_ascii_case("ALL"))
            });
        if !drops_all {
            missing_drop_all.push(c.name);
        }
        if let Some(adds) = c
            .value
            .pointer("/securityContext/capabilities/add")
            .and_then(Value::as_array)
        {
            for cap in adds.iter().filter_map(Value::as_str) {
                if cap != "NET_BIND_SERVICE" {
                    disallowed_add.push(format!("container \"{}\" adds {cap}", c.name));
                }
            }
        }
    }
    if !missing_drop_all.is_empty() {
        violations.push(format!(
            "unrestricted capabilities (containers {} must set securityContext.capabilities.drop=[\"ALL\"])",
            missing_drop_all.join(", ")
        ));
    }
    if !disallowed_add.is_empty() {
        violations.push(format!(
            "restricted capabilities ({})",
            disallowed_add.join(", ")
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restricted_compliant_pod() -> Value {
        json!({
            "metadata": { "name": "safe-pod" },
            "spec": {
                "securityContext": {
                    "runAsNonRoot": true,
                    "seccompProfile": { "type": "RuntimeDefault" }
                },
                "containers": [{
                    "name": "app",
                    "image": "nginx:1.27",
                    "securityContext": {
                        "allowPrivilegeEscalation": false,
                        "capabilities": { "drop": ["ALL"] }
                    }
                }]
            }
        })
    }

    #[test]
    fn restricted_compliant_pod_passes_all_profiles() {
        let pod = restricted_compliant_pod();
        assert_eq!(
            check_profile(&pod, PodSecurityLevel::Privileged),
            Vec::<String>::new()
        );
        assert_eq!(
            check_profile(&pod, PodSecurityLevel::Baseline),
            Vec::<String>::new()
        );
        assert_eq!(
            check_profile(&pod, PodSecurityLevel::Restricted),
            Vec::<String>::new()
        );
    }

    #[test]
    fn baseline_rejects_privileged_host_ns_host_path_host_port() {
        let pod = json!({
            "metadata": { "name": "bad-pod" },
            "spec": {
                "hostNetwork": true,
                "hostPID": true,
                "hostIPC": true,
                "volumes": [{ "name": "root", "hostPath": { "path": "/" } }],
                "containers": [{
                    "name": "c1",
                    "image": "busybox",
                    "ports": [{ "containerPort": 80, "hostPort": 8080 }],
                    "securityContext": {
                        "privileged": true,
                        "capabilities": { "add": ["SYS_ADMIN"] }
                    }
                }]
            }
        });
        let v = check_profile(&pod, PodSecurityLevel::Baseline);
        let joined = v.join(" | ");
        assert!(joined.contains("hostNetwork"), "got: {joined}");
        assert!(joined.contains("hostPID"), "got: {joined}");
        assert!(joined.contains("hostIPC"), "got: {joined}");
        assert!(joined.contains("privileged"), "got: {joined}");
        assert!(joined.contains("SYS_ADMIN"), "got: {joined}");
        assert!(joined.contains("hostPath"), "got: {joined}");
        assert!(joined.contains("hostPort=8080"), "got: {joined}");
    }

    #[test]
    fn restricted_rejects_missing_non_root_escalation_seccomp_drop_all() {
        let pod = json!({
            "metadata": { "name": "plain-pod" },
            "spec": {
                "containers": [{
                    "name": "app",
                    "image": "nginx"
                }]
            }
        });
        assert_eq!(
            check_profile(&pod, PodSecurityLevel::Baseline),
            Vec::<String>::new()
        );
        let v = check_profile(&pod, PodSecurityLevel::Restricted);
        let joined = v.join(" | ");
        assert!(joined.contains("allowPrivilegeEscalation"), "got: {joined}");
        assert!(joined.contains("runAsNonRoot"), "got: {joined}");
        assert!(joined.contains("seccompProfile"), "got: {joined}");
        assert!(joined.contains("ALL"), "got: {joined}");
    }

    #[test]
    fn policy_parses_enforce_warn_audit_and_defaults_to_privileged() {
        let default_pol = NamespacePodSecurityPolicy::from_labels(None).unwrap();
        assert_eq!(default_pol.enforce, PodSecurityLevel::Privileged);
        assert!(default_pol.warn.is_none());
        assert!(default_pol.audit.is_none());

        let labels = json!({
            "pod-security.kubernetes.io/enforce": "baseline",
            "pod-security.kubernetes.io/enforce-version": "v1.37",
            "pod-security.kubernetes.io/warn": "restricted",
            "pod-security.kubernetes.io/audit": "restricted"
        });
        let pol = NamespacePodSecurityPolicy::from_labels(Some(&labels)).unwrap();
        assert_eq!(pol.enforce, PodSecurityLevel::Baseline);
        assert_eq!(pol.enforce_version, "v1.37");
        assert_eq!(
            pol.warn,
            Some((PodSecurityLevel::Restricted, "latest".to_string()))
        );
        assert_eq!(
            pol.audit,
            Some((PodSecurityLevel::Restricted, "latest".to_string()))
        );
    }

    #[test]
    fn invalid_enforce_label_returns_error() {
        let labels = json!({ "pod-security.kubernetes.io/enforce": "bogus" });
        assert!(NamespacePodSecurityPolicy::from_labels(Some(&labels)).is_err());
    }
}
