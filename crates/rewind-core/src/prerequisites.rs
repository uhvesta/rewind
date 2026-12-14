//! External-service prerequisite detection from test/build failure logs and `CapsuleV1`.
//!
//! Identifies missing runtime dependencies (service discovery/DNS, message brokers,
//! auth/secrets config, databases) that prevent execution from reaching the target client
//! boundary or cause environment setup failures unrelated to injected faults.

use crate::capsule::CapsuleV1;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;

/// Category of missing external prerequisite detected in failure logs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrerequisiteKind {
    ServiceDiscovery,
    MessageBroker,
    AuthConfig,
    Database,
}

impl PrerequisiteKind {
    /// Canonical `snake_case` name for this prerequisite category.
    pub fn as_str(&self) -> &'static str {
        match self {
            PrerequisiteKind::ServiceDiscovery => "service_discovery",
            PrerequisiteKind::MessageBroker => "message_broker",
            PrerequisiteKind::AuthConfig => "auth_config",
            PrerequisiteKind::Database => "database",
        }
    }
}

impl fmt::Display for PrerequisiteKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured missing external-service prerequisite inferred from logs or a capsule.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingPrerequisite {
    pub kind: PrerequisiteKind,
    pub service_hint: String,
    pub evidence_line: String,
    pub occurred_before_target_call: bool,
    pub suggested_fix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_spec_snippet: Option<String>,
}

const SOURCE_FILE_EXTENSIONS: &[&str] = &[
    "java", "kt", "kts", "scala", "groovy", "py", "rs", "js", "jsx", "ts", "tsx", "go", "c",
    "cc", "cpp", "h", "hpp", "cs", "rb", "php", "swift",
];

fn trim_trailing_punct(s: &str) -> &str {
    s.trim_end_matches(|c: char| {
        matches!(c, ')' | ']' | '}' | ',' | ';' | '\'' | '"' | '.' | ':')
    })
}

fn trim_leading_punct(s: &str) -> &str {
    s.trim_start_matches(|c: char| matches!(c, '(' | '[' | '{' | '\'' | '"'))
}

fn is_valid_port_str(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit())
        && matches!(s.parse::<u16>(), Ok(p) if p >= 1)
}

fn is_host_candidate(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if host.starts_with('[') && host.ends_with(']') && host.len() > 2 {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.parse::<u8>().is_ok()) {
        return true;
    }
    if parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    {
        if let Some(tld) = parts.last() {
            let tld_lower = tld.to_ascii_lowercase();
            if SOURCE_FILE_EXTENSIONS.contains(&tld_lower.as_str()) {
                return false;
            }
            return true;
        }
    }
    // Single-label container/service hostnames like "kafka", "redis", "consul", "vault"
    !host.is_empty()
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && host.bytes().any(|b| b.is_ascii_alphabetic())
}

fn extract_scheme_url(line: &str, schemes: &[&str]) -> Option<(String, Option<String>)> {
    for scheme in schemes {
        if let Some(pos) = line.find(scheme) {
            let rest = &line[pos + scheme.len()..];
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ',')
                })
                .unwrap_or(rest.len());
            let url_body = trim_trailing_punct(&rest[..end]);
            if url_body.is_empty() {
                continue;
            }
            let (auth_raw, path_raw) = match url_body.find('/') {
                Some(slash) => (&url_body[..slash], Some(&url_body[slash..])),
                None => (url_body, None),
            };
            let auth_no_userinfo = auth_raw
                .rsplit_once('@')
                .map(|(_, host)| host)
                .unwrap_or(auth_raw)
                .trim();
            if auth_no_userinfo.is_empty() {
                continue;
            }
            let path = path_raw.and_then(|p| {
                let clean = p.split(['?', '#']).next().unwrap_or("");
                if clean.is_empty() {
                    None
                } else {
                    Some(clean.to_string())
                }
            });
            return Some((auth_no_userinfo.to_string(), path));
        }
    }
    None
}

fn extract_host_port(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b':' {
            continue;
        }
        let after = &line[idx + 1..];
        let port_len = after
            .bytes()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if port_len == 0 {
            continue;
        }
        let port_str = &after[..port_len];
        if !is_valid_port_str(port_str) {
            continue;
        }
        if let Some(next_ch) = after[port_len..].chars().next() {
            if next_ch.is_ascii_alphanumeric() || next_ch == ':' {
                continue;
            }
        }
        let before = &line[..idx];
        let host_start = before
            .rfind(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'))
            })
            .map(|i| i + 1)
            .unwrap_or(0);
        let host = &before[host_start..];
        if !host.is_empty() && is_host_candidate(host) {
            return Some(format!("{host}:{port_str}"));
        }
    }
    None
}

fn extract_k8s_service_host(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let pos = lower.find(".svc.cluster.local")?;
    let start = line[..pos]
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-')))
        .map(|i| i + 1)
        .unwrap_or(0);
    let after_suffix = pos + ".svc.cluster.local".len();
    let end = line[after_suffix..]
        .find(|c: char| {
            c.is_whitespace() || matches!(c, '/' | '"' | '\'' | ')' | ']' | '>' | ',' | ';')
        })
        .map(|rel| after_suffix + rel)
        .unwrap_or(line.len());
    let candidate = trim_trailing_punct(&line[start..end]);
    if candidate.is_empty() {
        None
    } else {
        Some(candidate.to_string())
    }
}

fn extract_unknown_host_token(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let pos = lower.find("unknownhostexception")?;
    let mut rest = line[pos + "unknownhostexception".len()..].trim_start();
    if let Some(stripped) = rest.strip_prefix(':') {
        rest = stripped.trim_start();
    }
    let tok = rest.split_whitespace().next()?;
    let cleaned = trim_trailing_punct(trim_leading_punct(tok));
    if cleaned.is_empty() {
        return None;
    }
    let cleaned_lower = cleaned.to_ascii_lowercase();
    if matches!(
        cleaned_lower.as_str(),
        "name" | "nodename" | "failed" | "temporary" | "unknown" | "host"
    ) {
        return None;
    }
    let host_part = cleaned.split(':').next().unwrap_or(cleaned);
    if is_host_candidate(host_part) {
        Some(cleaned.to_string())
    } else {
        None
    }
}

fn extract_jdbc_hint(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let pos = lower.find("jdbc:")?;
    let rest = &line[pos + "jdbc:".len()..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | ',' | ';'))
        .unwrap_or(rest.len());
    let jdbc_body = &rest[..end];
    if let Some((_, after_slashes)) = jdbc_body.split_once("://") {
        let authority_end = after_slashes
            .find(['/', '?', ';'])
            .unwrap_or(after_slashes.len());
        let auth = trim_trailing_punct(&after_slashes[..authority_end]);
        let auth_no_userinfo = auth.rsplit_once('@').map(|(_, h)| h).unwrap_or(auth);
        if !auth_no_userinfo.is_empty() {
            return Some(auth_no_userinfo.to_string());
        }
    }
    let subproto = jdbc_body.split(':').next().unwrap_or("").trim();
    if subproto.is_empty() {
        None
    } else {
        Some(subproto.to_ascii_lowercase())
    }
}

fn build_http_replay_snippet(authority: &str, path: Option<&str>, body: &str) -> String {
    let spec = crate::fault_spec::FaultSpecV1 {
        schema_version: crate::fault_spec::FAULT_SPEC_SCHEMA_VERSION.to_string(),
        description: None,
        rules: vec![crate::fault_spec::FaultRule {
            boundary: crate::fault_spec::FaultBoundary::Http,
            authority: Some(authority.to_string()),
            path_or_method: path.filter(|p| !p.is_empty()).map(str::to_string),
            nth_call: None,
            seed: None,
            action: crate::fault_spec::FaultAction::ReplayResponse {
                http_status: Some(200),
                headers: Default::default(),
                body: Some(body.to_string()),
                body_base64: false,
                grpc_status: None,
                grpc_payload: None,
                grpc_payload_base64: false,
                delay_ms: None,
            },
        }],
    };
    let json = serde_json::to_string(&spec).unwrap_or_else(|_| "{}".to_string());
    let quoted = format!("'{}'", json.replace('\'', "'\\''"));
    format!("rewind check --fault-spec {quoted} -- <TARGET>")
}

fn detect_service_discovery(
    line: &str,
    lower: &str,
    occurred_before_target_call: bool,
) -> Option<MissingPrerequisite> {
    let is_dns = lower.contains("unknownhostexception")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname provided")
        || lower.contains(".svc.cluster.local");
    let is_consul = lower.contains("consul") || lower.contains(":8500");
    let is_eureka = lower.contains("eureka")
        || lower.contains(":8761")
        || lower.contains("discoveryclient");
    let is_zookeeper = lower.contains("zookeeper")
        || lower.contains(":2181")
        || lower.contains("keeperexception");
    let is_etcd = lower.contains("etcd") || lower.contains(":2379");

    if !(is_dns || is_consul || is_eureka || is_zookeeper || is_etcd) {
        return None;
    }

    let url_target = extract_scheme_url(line, &["https://", "http://"]);
    let extracted_host = extract_k8s_service_host(line)
        .or_else(|| url_target.as_ref().map(|(a, _)| a.clone()))
        .or_else(|| extract_unknown_host_token(line))
        .or_else(|| extract_host_port(line));

    let service_hint = if let Some(host) = extracted_host.clone() {
        host
    } else if is_consul {
        "consul".to_string()
    } else if is_eureka {
        "eureka".to_string()
    } else if is_zookeeper {
        "zookeeper".to_string()
    } else if is_etcd {
        "etcd".to_string()
    } else {
        "dns".to_string()
    };

    let authority_for_snippet = if let Some(host) = extracted_host {
        host
    } else if is_consul {
        "consul:8500".to_string()
    } else if is_eureka {
        "eureka:8761".to_string()
    } else if is_etcd {
        "etcd:2379".to_string()
    } else if is_zookeeper {
        "zookeeper:2181".to_string()
    } else {
        "<host>".to_string()
    };

    let suggested_fix = if is_consul {
        format!(
            "Start a local Consul agent or configure static service addresses for '{service_hint}', or stub HTTP discovery calls via Rewind replay_response."
        )
    } else if is_eureka {
        format!(
            "Disable Eureka client registration/fetch in tests or provide a local Eureka mock/replay spec for '{service_hint}'."
        )
    } else if is_zookeeper {
        format!(
            "Start a local ZooKeeper ensemble (port 2181) or point '{service_hint}' to an embedded test server."
        )
    } else if is_etcd {
        format!(
            "Start a local etcd node (port 2379) or replay etcd HTTP API responses for '{service_hint}'."
        )
    } else {
        format!(
            "Configure DNS/hosts resolution for '{service_hint}' or mock outbound HTTP calls using a Rewind replay_response fault spec."
        )
    };

    let replay_spec_snippet = Some(build_http_replay_snippet(
        &authority_for_snippet,
        url_target.as_ref().and_then(|(_, p)| p.as_deref()),
        "{}",
    ));

    Some(MissingPrerequisite {
        kind: PrerequisiteKind::ServiceDiscovery,
        service_hint,
        evidence_line: line.to_string(),
        occurred_before_target_call,
        suggested_fix,
        replay_spec_snippet,
    })
}

fn detect_message_broker(
    line: &str,
    lower: &str,
    occurred_before_target_call: bool,
) -> Option<MissingPrerequisite> {
    let is_kafka = lower.contains("org.apache.kafka")
        || lower.contains("bootstrap broker")
        || lower.contains("kafkaexception")
        || lower.contains("brokernotavailableexception")
        || lower.contains(":9092")
        || (lower.contains("timeoutexception")
            && (lower.contains("topic")
                || lower.contains("metadata")
                || lower.contains("broker")
                || lower.contains("kafka")));
    let is_rabbitmq = lower.contains("amqp://")
        || lower.contains("rabbitmq")
        || lower.contains("com.rabbitmq")
        || lower.contains(":5672");
    let is_redis = lower.contains("jedis")
        || lower.contains("lettuce")
        || lower.contains("redis")
        || lower.contains(":6379");
    let is_activemq = lower.contains("activemq") || lower.contains(":61616");
    let is_pulsar = lower.contains("pulsar://") || lower.contains(":6650");
    let is_nats = lower.contains("nats://") || lower.contains(":4222");

    if !(is_kafka || is_rabbitmq || is_redis || is_activemq || is_pulsar || is_nats) {
        return None;
    }

    let scheme_auth = extract_scheme_url(line, &["amqp://", "pulsar://", "nats://"])
        .map(|(a, _)| a);
    let host_port = scheme_auth.or_else(|| extract_host_port(line));

    let (service_hint, suggested_fix) = if is_kafka {
        let hint = host_port.unwrap_or_else(|| "kafka".to_string());
        (
            hint,
            "Start a local/Testcontainers Kafka broker (port 9092) or disable Kafka producer/consumer auto-configuration in this test.".to_string(),
        )
    } else if is_rabbitmq {
        let hint = host_port.unwrap_or_else(|| "rabbitmq".to_string());
        (
            hint,
            "Start a local RabbitMQ/AMQP broker (port 5672) or configure an in-memory test binder.".to_string(),
        )
    } else if is_redis {
        let hint = host_port.unwrap_or_else(|| "redis".to_string());
        (
            hint,
            "Start a local Redis server (port 6379) or point Jedis/Lettuce to an embedded test Redis instance.".to_string(),
        )
    } else if is_activemq {
        let hint = host_port.unwrap_or_else(|| "activemq".to_string());
        (
            hint,
            "Start a local ActiveMQ broker (port 61616) or switch to an embedded vm:// broker for tests.".to_string(),
        )
    } else if is_pulsar {
        let hint = host_port.unwrap_or_else(|| "pulsar".to_string());
        (
            hint,
            "Start a local Apache Pulsar standalone broker (port 6650) or stub the Pulsar client in tests.".to_string(),
        )
    } else {
        let hint = host_port.unwrap_or_else(|| "nats".to_string());
        (
            hint,
            "Start a local NATS server (port 4222) or stub the NATS connection in tests.".to_string(),
        )
    };

    Some(MissingPrerequisite {
        kind: PrerequisiteKind::MessageBroker,
        service_hint,
        evidence_line: line.to_string(),
        occurred_before_target_call,
        suggested_fix,
        replay_spec_snippet: None,
    })
}

fn detect_auth_config(
    line: &str,
    lower: &str,
    occurred_before_target_call: bool,
) -> Option<MissingPrerequisite> {
    let is_oauth = lower.contains("oauth")
        || lower.contains("oidc")
        || lower.contains("token endpoint")
        || lower.contains(".well-known/openid-configuration")
        || lower.contains("jwks")
        || lower.contains("invalid_client");
    let is_vault = lower.contains("vault_token") || (lower.contains("vault") && lower.contains(":8200"));
    let is_cloud_creds = lower.contains("google_application_credentials")
        || lower.contains("unable to load credentials")
        || lower.contains("defaultcredentialsprovider")
        || lower.contains("sdkclientexception")
        || lower.contains("aws_access_key_id");
    let is_kerberos = lower.contains("krbexception")
        || lower.contains("gssexception")
        || lower.contains("krb5");
    let is_tls_store = lower.contains("javax.net.ssl.truststore")
        || lower.contains("javax.net.ssl.keystore")
        || lower.contains("pkix path building failed");
    let is_explicit_auth = lower.contains("401 unauthorized")
        || lower.contains("403 forbidden")
        || lower.contains("unauthenticated");

    if !(is_oauth
        || is_vault
        || is_cloud_creds
        || is_kerberos
        || is_tls_store
        || is_explicit_auth)
    {
        return None;
    }

    let url_target = extract_scheme_url(line, &["https://", "http://"]);
    let host_port = url_target
        .as_ref()
        .map(|(a, _)| a.clone())
        .or_else(|| extract_host_port(line));

    let (service_hint, suggested_fix, replay_spec_snippet) = if is_oauth {
        let authority = host_port
            .clone()
            .unwrap_or_else(|| "oauth2".to_string());
        let snippet_auth = host_port.unwrap_or_else(|| "<auth-host>".to_string());
        let snippet_path = url_target
            .as_ref()
            .and_then(|(_, p)| p.as_deref())
            .unwrap_or("/oauth/token");
        let snippet = build_http_replay_snippet(
            &snippet_auth,
            Some(snippet_path),
            r#"{"access_token":"test-token","token_type":"Bearer","expires_in":3600}"#,
        );
        (
            authority,
            "Provide test OAuth2/OIDC client credentials or replay the token/JWKS endpoint with a Rewind replay_response fault spec.".to_string(),
            Some(snippet),
        )
    } else if is_vault {
        let hint = host_port.unwrap_or_else(|| "vault".to_string());
        (
            hint,
            "Set VAULT_TOKEN / VAULT_ADDR for a local dev Vault instance or disable Vault secret loading in tests.".to_string(),
            None,
        )
    } else if is_cloud_creds {
        let hint = if lower.contains("google_application_credentials")
            || lower.contains("gcp")
            || lower.contains("google")
        {
            "gcp-credentials".to_string()
        } else if lower.contains("aws_access_key_id")
            || lower.contains("defaultcredentialsprovider")
            || lower.contains("sdkclientexception")
            || lower.contains("aws")
        {
            "aws-credentials".to_string()
        } else {
            "cloud-credentials".to_string()
        };
        let fix = if hint == "gcp-credentials" {
            "Set GOOGLE_APPLICATION_CREDENTIALS or configure a mock/NoCredentialsProvider for GCP clients in tests.".to_string()
        } else {
            "Set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY (or static test credentials provider) or point the SDK to a local mock endpoint.".to_string()
        };
        (hint, fix, None)
    } else if is_kerberos {
        (
            "kerberos".to_string(),
            "Configure krb5.conf and a valid test keytab or disable Kerberos/SPNEGO authentication in tests.".to_string(),
            None,
        )
    } else if is_tls_store {
        (
            "tls-truststore".to_string(),
            "Provide valid javax.net.ssl.trustStore / keyStore JVM properties or import the test CA certificate.".to_string(),
            None,
        )
    } else {
        let hint = host_port.clone().unwrap_or_else(|| "auth-endpoint".to_string());
        let snippet = url_target.as_ref().map(|(auth, path)| {
            build_http_replay_snippet(auth, path.as_deref(), "{}")
        });
        (
            hint,
            "Configure valid test authentication tokens/credentials or mock the authenticated HTTP endpoint with Rewind replay_response.".to_string(),
            snippet,
        )
    };

    Some(MissingPrerequisite {
        kind: PrerequisiteKind::AuthConfig,
        service_hint,
        evidence_line: line.to_string(),
        occurred_before_target_call,
        suggested_fix,
        replay_spec_snippet,
    })
}

fn detect_database(
    line: &str,
    lower: &str,
    occurred_before_target_call: bool,
) -> Option<MissingPrerequisite> {
    let is_postgres = lower.contains("psqlexception")
        || lower.contains("postgresql")
        || lower.contains(":5432");
    let is_mysql = lower.contains("communicationsexception")
        || lower.contains("mysql")
        || lower.contains(":3306");
    let is_mongo = lower.contains("mongotimeoutexception")
        || lower.contains("mongodb://")
        || lower.contains(":27017");
    let is_jdbc = lower.contains("jdbc:") || lower.contains("hikaripool");

    if !(is_postgres || is_mysql || is_mongo || is_jdbc) {
        return None;
    }

    let jdbc_hint = extract_jdbc_hint(line);
    let mongo_hint = extract_scheme_url(line, &["mongodb://"]).map(|(a, _)| a);
    let host_port = extract_host_port(line);

    let service_hint = jdbc_hint
        .or(mongo_hint)
        .or(host_port)
        .unwrap_or_else(|| {
            if is_postgres {
                "postgresql".to_string()
            } else if is_mysql {
                "mysql".to_string()
            } else if is_mongo {
                "mongodb".to_string()
            } else {
                "jdbc".to_string()
            }
        });

    let suggested_fix = if is_mongo {
        format!(
            "Start a local MongoDB instance (port 27017) or configure an embedded/Testcontainers MongoDB for '{service_hint}'."
        )
    } else if is_postgres {
        format!(
            "Start a local PostgreSQL instance (port 5432) / Testcontainers DB or configure an in-memory test datasource for '{service_hint}'."
        )
    } else if is_mysql {
        format!(
            "Start a local MySQL instance (port 3306) / Testcontainers DB or configure an in-memory test datasource for '{service_hint}'."
        )
    } else {
        format!(
            "Ensure the JDBC database '{service_hint}' is running and reachable, or configure an embedded H2/Testcontainers datasource."
        )
    };

    Some(MissingPrerequisite {
        kind: PrerequisiteKind::Database,
        service_hint,
        evidence_line: line.to_string(),
        occurred_before_target_call,
        suggested_fix,
        replay_spec_snippet: None,
    })
}

/// Detect missing external-service prerequisites from a raw log or stack-trace string.
pub fn detect_missing_prerequisites(
    text: &str,
    target_call_reached: bool,
) -> Vec<MissingPrerequisite> {
    let lines: Vec<&str> = text.lines().collect();
    detect_missing_prerequisites_from_lines(&lines, target_call_reached)
}

/// Detect missing external-service prerequisites from pre-split log/trace lines.
pub fn detect_missing_prerequisites_from_lines(
    lines: &[&str],
    target_call_reached: bool,
) -> Vec<MissingPrerequisite> {
    let mut results = Vec::new();
    let mut seen: HashSet<(PrerequisiteKind, String)> = HashSet::new();
    let occurred_before_target_call = !target_call_reached;

    for raw_line in lines {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();

        let candidates = [
            detect_service_discovery(line, &lower, occurred_before_target_call),
            detect_message_broker(line, &lower, occurred_before_target_call),
            detect_auth_config(line, &lower, occurred_before_target_call),
            detect_database(line, &lower, occurred_before_target_call),
        ];

        for item in candidates.into_iter().flatten() {
            let key = (item.kind, item.service_hint.to_ascii_lowercase());
            if seen.insert(key) {
                results.push(item);
            }
        }
    }

    results
}

fn push_exception_chain_lines(
    chain: &[crate::capsule::CapsuleExceptionEntry],
    out: &mut String,
) {
    for entry in chain {
        match (entry.r#type.as_deref(), entry.message.as_deref()) {
            (Some(t), Some(m)) => {
                out.push_str(t);
                out.push_str(": ");
                out.push_str(m);
                out.push('\n');
            }
            (Some(t), None) => {
                out.push_str(t);
                out.push('\n');
            }
            (None, Some(m)) => {
                out.push_str(m);
                out.push('\n');
            }
            (None, None) => {}
        }
    }
}

/// Detect missing external-service prerequisites across a `CapsuleV1` failure capsule.
pub fn detect_missing_prerequisites_from_capsule(
    capsule: &CapsuleV1,
    target_call_reached: bool,
) -> Vec<MissingPrerequisite> {
    let mut text = String::new();

    for failure in &capsule.failures {
        if let Some(summary) = &failure.summary {
            text.push_str(summary);
            text.push('\n');
        }
        push_exception_chain_lines(&failure.exception_chain, &mut text);
    }

    for run in &capsule.test_runs {
        if run.outcome.eq_ignore_ascii_case("passed")
            || run.outcome.eq_ignore_ascii_case("skipped")
        {
            continue;
        }
        if let Some(msg) = &run.failure_message {
            text.push_str(msg);
            text.push('\n');
        }
        push_exception_chain_lines(&run.exception_chain, &mut text);
        for frame in &run.failure_stack {
            text.push_str(frame);
            text.push('\n');
        }
    }

    for task in &capsule.tasks {
        if let Some(summary) = &task.failure_summary {
            text.push_str(summary);
            text.push('\n');
        }
        push_exception_chain_lines(&task.exception_chain, &mut text);
    }

    detect_missing_prerequisites(&text, target_call_reached)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capsule::{
        CapsuleExceptionEntry, CapsuleFailure, CapsuleHostInfo, CapsuleTaskRecord, CapsuleTestRun,
        CAPSULE_SCHEMA_VERSION,
    };

    #[test]
    fn prerequisite_kind_as_str_and_display() {
        assert_eq!(PrerequisiteKind::ServiceDiscovery.as_str(), "service_discovery");
        assert_eq!(PrerequisiteKind::MessageBroker.as_str(), "message_broker");
        assert_eq!(PrerequisiteKind::AuthConfig.as_str(), "auth_config");
        assert_eq!(PrerequisiteKind::Database.as_str(), "database");
        assert_eq!(
            format!("{}", PrerequisiteKind::ServiceDiscovery),
            "service_discovery"
        );
    }

    #[test]
    fn detects_service_discovery_dns_k8s_consul_eureka_zookeeper_etcd() {
        let log = "\
java.net.UnknownHostException: api.internal
java.net.UnknownHostException: orders.prod.svc.cluster.local: Name or service not known
com.ecwid.consul.transport.TransportException: Connection refused localhost:8500
com.netflix.discovery.DiscoveryClient: Cannot execute request on any known server at http://eureka.internal:8761/eureka/
org.apache.zookeeper.KeeperException$ConnectionLossException: KeeperErrorCode = ConnectionLoss for /config
io.etcd.jetcd.common.exception.EtcdException: failed to connect to http://etcd.internal:2379
";
        let found = detect_missing_prerequisites(log, false);
        assert_eq!(found.len(), 6, "found: {found:#?}");

        assert!(found.iter().all(|p| p.kind == PrerequisiteKind::ServiceDiscovery));
        assert!(found.iter().all(|p| p.occurred_before_target_call));

        assert_eq!(found[0].service_hint, "api.internal");
        let api_snippet = found[0].replay_spec_snippet.as_deref().unwrap();
        assert!(api_snippet.starts_with("rewind check --fault-spec '"));
        assert!(api_snippet.contains("\"authority\":\"api.internal\""));
        assert!(api_snippet.contains("\"httpStatus\":200"));

        assert_eq!(found[1].service_hint, "orders.prod.svc.cluster.local");
        assert!(found[1]
            .replay_spec_snippet
            .as_deref()
            .unwrap()
            .contains("\"authority\":\"orders.prod.svc.cluster.local\""));

        assert_eq!(found[2].service_hint, "localhost:8500");
        assert_eq!(found[3].service_hint, "eureka.internal:8761");
        assert_eq!(found[4].service_hint, "zookeeper");
        assert_eq!(found[5].service_hint, "etcd.internal:2379");
    }

    #[test]
    fn detects_message_brokers_kafka_rabbitmq_redis_activemq_pulsar_nats() {
        let log = "\
org.apache.kafka.clients.NetworkClient: Bootstrap broker kafka-1.internal:9092 disconnected
java.util.concurrent.TimeoutException: Topic orders-events not present in metadata after 60000 ms
com.rabbitmq.client.ShutdownSignalException: connection error amqp://rabbit.local:5672/vhost
io.lettuce.core.RedisConnectionException: Unable to connect to localhost:6379
javax.jms.JMSException: Could not connect to broker URL: tcp://activemq.internal:61616
org.apache.pulsar.client.api.PulsarClientException: Connection refused pulsar://pulsar.internal:6650
io.nats.client.NatsConnection: Unable to connect to nats://nats.internal:4222
";
        let found = detect_missing_prerequisites(log, true);
        assert_eq!(found.len(), 7, "found: {found:#?}");
        assert!(found.iter().all(|p| p.kind == PrerequisiteKind::MessageBroker));
        assert!(found.iter().all(|p| !p.occurred_before_target_call));

        assert_eq!(found[0].service_hint, "kafka-1.internal:9092");
        assert_eq!(found[1].service_hint, "kafka");
        assert_eq!(found[2].service_hint, "rabbit.local:5672");
        assert_eq!(found[3].service_hint, "localhost:6379");
        assert_eq!(found[4].service_hint, "activemq.internal:61616");
        assert_eq!(found[5].service_hint, "pulsar.internal:6650");
        assert_eq!(found[6].service_hint, "nats.internal:4222");
    }

    #[test]
    fn detects_auth_config_oauth_cloud_creds_vault_and_stores() {
        let log = "\
org.springframework.security.oauth2.core.OAuth2AuthorizationException: [invalid_client] failed calling token endpoint https://auth.example.com/oauth2/token
java.io.IOException: The Application Default Credentials are not available. Set GOOGLE_APPLICATION_CREDENTIALS.
software.amazon.awssdk.core.exception.SdkClientException: Unable to load credentials from any of the providers in the chain DefaultCredentialsProvider
org.springframework.vault.VaultException: VAULT_TOKEN must be set when connecting to http://vault.internal:8200
javax.net.ssl.SSLHandshakeException: PKIX path building failed: unable to find valid certification path (javax.net.ssl.trustStore)
javax.security.auth.login.LoginException: KrbException: Cannot locate default realm
";
        let found = detect_missing_prerequisites(log, false);
        assert_eq!(found.len(), 6, "found: {found:#?}");
        assert!(found.iter().all(|p| p.kind == PrerequisiteKind::AuthConfig));

        assert_eq!(found[0].service_hint, "auth.example.com");
        let oauth_snippet = found[0].replay_spec_snippet.as_deref().unwrap();
        assert!(oauth_snippet.starts_with("rewind check --fault-spec '"));
        assert!(oauth_snippet.contains("\"authority\":\"auth.example.com\""));
        assert!(oauth_snippet.contains("\"pathOrMethod\":\"/oauth2/token\""));
        assert!(oauth_snippet.contains("access_token"));

        assert_eq!(found[1].service_hint, "gcp-credentials");
        assert_eq!(found[2].service_hint, "aws-credentials");
        assert_eq!(found[3].service_hint, "vault.internal:8200");
        assert_eq!(found[4].service_hint, "tls-truststore");
        assert_eq!(found[5].service_hint, "kerberos");
    }

    #[test]
    fn detects_databases_and_deduplicates_deterministically() {
        let lines = [
            "org.postgresql.util.PSQLException: Connection to db.internal:5432 refused",
            "org.postgresql.util.PSQLException: Connection to db.internal:5432 refused",
            "com.mysql.cj.jdbc.exceptions.CommunicationsException: Communications link failure to jdbc:mysql://mysql.local:3306/orders",
            "com.mongodb.MongoTimeoutException: Timed out waiting for server at mongodb://mongo.local:27017/app",
            "com.zaxxer.hikari.pool.HikariPool$PoolInitializationException: Failed to initialize pool for jdbc:postgresql://pg.local:5432/app",
        ];
        let found = detect_missing_prerequisites_from_lines(&lines, false);
        assert_eq!(found.len(), 4, "found: {found:#?}");
        assert!(found.iter().all(|p| p.kind == PrerequisiteKind::Database));
        assert_eq!(found[0].service_hint, "db.internal:5432");
        assert_eq!(found[1].service_hint, "mysql.local:3306");
        assert_eq!(found[2].service_hint, "mongo.local:27017");
        assert_eq!(found[3].service_hint, "pg.local:5432");
    }

    #[test]
    fn detects_prerequisites_from_capsule_and_skips_passed_tests() {
        let capsule = CapsuleV1 {
            schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-12T00:00:00Z".to_string(),
            profile_tier: None,
            requested_tasks: vec![],
            build_outcome: Some("FAILED".to_string()),
            host: CapsuleHostInfo {
                os: "linux".to_string(),
                ..Default::default()
            },
            git: None,
            tasks: vec![CapsuleTaskRecord {
                order: 1,
                task_path: ":test".to_string(),
                start_ms: 0,
                duration_ms: 10,
                outcome: "FAILED".to_string(),
                failure_summary: Some(
                    "Unable to reach Redis at redis.internal:6379".to_string(),
                ),
                exception_chain: vec![],
            }],
            test_launches: vec![],
            test_runs: vec![
                CapsuleTestRun {
                    order: 1,
                    task_path: ":test".to_string(),
                    class_name: Some("HealthyTest".to_string()),
                    method_name: "ok".to_string(),
                    display_name: "ok()".to_string(),
                    outcome: "PASSED".to_string(),
                    start_ms: 0,
                    duration_ms: 1,
                    fork: None,
                    failure_message: Some(
                        "Ignored UnknownHostException: passed.only.internal".to_string(),
                    ),
                    failure_stack: vec![],
                    exception_chain: vec![],
                },
                CapsuleTestRun {
                    order: 2,
                    task_path: ":test".to_string(),
                    class_name: Some("OrderTest".to_string()),
                    method_name: "failsBeforeCall".to_string(),
                    display_name: "failsBeforeCall()".to_string(),
                    outcome: "FAILED".to_string(),
                    start_ms: 1,
                    duration_ms: 5,
                    fork: None,
                    failure_message: Some(
                        "org.postgresql.util.PSQLException: Connection to localhost:5432 refused"
                            .to_string(),
                    ),
                    failure_stack: vec![],
                    exception_chain: vec![],
                },
            ],
            failures: vec![CapsuleFailure {
                kind: "test".to_string(),
                task_path: ":test".to_string(),
                class_name: Some("OrderTest".to_string()),
                method_name: Some("failsBeforeCall".to_string()),
                fork: None,
                summary: None,
                exception_chain: vec![CapsuleExceptionEntry {
                    r#type: Some("java.net.UnknownHostException".to_string()),
                    message: Some("orders.prod.svc.cluster.local".to_string()),
                }],
            }],
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };

        let found = detect_missing_prerequisites_from_capsule(&capsule, false);
        assert_eq!(found.len(), 3, "found: {found:#?}");
        assert_eq!(found[0].kind, PrerequisiteKind::ServiceDiscovery);
        assert_eq!(found[0].service_hint, "orders.prod.svc.cluster.local");
        assert!(found[0].occurred_before_target_call);

        assert_eq!(found[1].kind, PrerequisiteKind::Database);
        assert_eq!(found[1].service_hint, "localhost:5432");

        assert_eq!(found[2].kind, PrerequisiteKind::MessageBroker);
        assert_eq!(found[2].service_hint, "redis.internal:6379");
    }
}
