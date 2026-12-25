pub mod parameter_batch;
pub mod alter;
pub mod data;
pub mod design;
pub mod dictionary;
pub mod event_tools;
pub mod exec;
pub mod io;
pub mod xlsx_writer;
pub mod iotdb;
pub mod mongodb;
pub mod meta;
pub mod maintenance;
pub mod native_copy;
pub mod pool;
pub mod parameters;
pub mod redis_ops;
pub mod redis_tools;
pub mod ssh;
pub mod sessions;
pub mod schema_objects;
pub mod sequence_tools;
pub mod sync;

use crate::error::{AppError, AppResult};
use crate::model::{ConnectionConfig, DriverKind};

pub fn relational_only<T>(action: &str) -> AppResult<T> {
    Err(AppError::msg(format!("{action} requires a relational connection")))
}

pub fn build_url(cfg: &ConnectionConfig) -> AppResult<String> {
    build_url_with(cfg, None)
}

/// The DB host/port a tunnel should forward to (from the SSH server's view),
/// applying driver defaults. Not meaningful for SQLite.
fn nonempty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

pub fn target_addr(cfg: &ConnectionConfig) -> (String, u16) {
    let raw_host = nonempty(cfg.host.as_deref()).unwrap_or("localhost");
    // Normalize bracketed IPv6 literals (e.g. `[::1]` -> `::1`) so native CLI
    // tools (`pg_dump --host`, `mysqldump --host`) and `ssh -L` receive a raw
    // IP address and apply their own bracketing cleanly.
    let host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .filter(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok())
        .unwrap_or(raw_host)
        .to_string();
    let port = cfg.port.or_else(|| cfg.driver.default_port()).unwrap_or(0);
    (host, port)
}

/// Validate a single host (domain, IPv4, or bare/bracketed IPv6) and format it
/// safely for URL authority placement (IPv6 literals become `[...]`). Rejects
/// URI delimiters that could inject credentials, extra hosts, paths, or query
/// parameters.
fn parse_url_host(raw: &str, driver_label: &str) -> AppResult<url::Host<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::msg(format!("Invalid {driver_label} host")));
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<std::net::Ipv6Addr>() {
        return Ok(url::Host::Ipv6(ip));
    }
    if trimmed.contains([',', '%', '/', '?', '#', '@', '\\', ' ']) {
        return Err(AppError::msg(format!("Invalid {driver_label} host")));
    }
    url::Host::parse(trimmed)
        .map_err(|_| AppError::msg(format!("Invalid {driver_label} host")))
}

/// Normalized explicit TLS modes. An omitted value is kept distinct for
/// backward compatibility with SQLx's driver defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    Disable,
    Require,
    VerifyCa,
    VerifyFull,
}

pub fn ssl_mode_of(cfg: &ConnectionConfig) -> Option<SslMode> {
    match cfg.ssl_mode.as_deref().map(str::trim) {
        Some("disable") => Some(SslMode::Disable),
        Some("require") => Some(SslMode::Require),
        Some("verify-ca") | Some("verify_ca") => Some(SslMode::VerifyCa),
        Some("verify-full") | Some("verify_full") => Some(SslMode::VerifyFull),
        _ => None,
    }
}

/// Build a connection URL. When `addr_override` is set it replaces the
/// configured host/port with an SSH tunnel's local endpoint. Full hostname
/// verification cannot be preserved through that endpoint, so reject the
/// combination instead of silently weakening the user's TLS policy.
pub fn build_url_with(
    cfg: &ConnectionConfig,
    addr_override: Option<(&str, u16)>,
) -> AppResult<String> {
    let ssl = ssl_mode_of(cfg);
    if addr_override.is_some() && ssl == Some(SslMode::VerifyFull) {
        let alternative = if cfg.driver == DriverKind::Mongodb {
            "disable"
        } else {
            "require"
        };
        return Err(AppError::msg(format!(
            "verify-full TLS cannot be used through an SSH tunnel because the client connects to localhost; choose {alternative} explicitly or connect directly"
        )));
    }
    match cfg.driver {
        DriverKind::Sqlite => {
            let path = nonempty(cfg.file_path.as_deref())
                .or_else(|| nonempty(cfg.database.as_deref()))
                .ok_or_else(|| AppError::msg("SQLite requires a file path"))?;
            Ok(sqlite_connect_url(path))
        }
        DriverKind::Postgres => {
            let (host, port) = addr_override.unwrap_or_else(|| {
                (
                    nonempty(cfg.host.as_deref()).unwrap_or("localhost"),
                    cfg.port.unwrap_or(5432),
                )
            });
            let host = parse_url_host(host, "Postgres")?;
            let db = nonempty(cfg.database.as_deref()).unwrap_or("postgres");
            let user = nonempty(cfg.username.as_deref())
                .ok_or_else(|| AppError::msg("Postgres requires a username"))?;
            let pw = cfg.password.as_deref().unwrap_or("");
            let mut url = format!(
                "postgres://{}:{}@{}:{}/{}",
                url_enc(user),
                url_enc(pw),
                host,
                port,
                url_enc(db)
            );
            if let Some(mode) = ssl {
                let v = match mode {
                    SslMode::Disable => "disable",
                    SslMode::Require => "require",
                    SslMode::VerifyCa => "verify-ca",
                    SslMode::VerifyFull => "verify-full",
                };
                url.push_str("?sslmode=");
                url.push_str(v);
            }
            Ok(url)
        }
        DriverKind::Mysql => {
            let (host, port) = addr_override.unwrap_or_else(|| {
                (
                    nonempty(cfg.host.as_deref()).unwrap_or("localhost"),
                    cfg.port.unwrap_or(3306),
                )
            });
            let host = parse_url_host(host, "MySQL")?;
            let db = nonempty(cfg.database.as_deref()).unwrap_or("");
            let user = nonempty(cfg.username.as_deref())
                .ok_or_else(|| AppError::msg("MySQL requires a username"))?;
            let pw = cfg.password.as_deref().unwrap_or("");
            let mut url = format!(
                "mysql://{}:{}@{}:{}/{}",
                url_enc(user),
                url_enc(pw),
                host,
                port,
                url_enc(db)
            );
            if let Some(mode) = ssl {
                let v = match mode {
                    SslMode::Disable => "DISABLED",
                    SslMode::Require => "REQUIRED",
                    SslMode::VerifyCa => "VERIFY_CA",
                    SslMode::VerifyFull => "VERIFY_IDENTITY",
                };
                url.push_str("?ssl-mode=");
                url.push_str(v);
            }
            Ok(url)
        }
        DriverKind::Redis => {
            let (host, port) = addr_override.unwrap_or_else(|| {
                (
                    nonempty(cfg.host.as_deref()).unwrap_or("localhost"),
                    cfg.port.unwrap_or(6379),
                )
            });
            let host = parse_url_host(host, "Redis")?;
            // ACL user (Redis 6+) goes in the userinfo segment; legacy
            // `requirepass`-only servers use empty user with the password.
            let user = nonempty(cfg.username.as_deref()).unwrap_or("");
            let pw = cfg.password.as_deref().unwrap_or("");
            // `database` field doubles as the numeric DB index (0..15 by default).
            let db_idx: u8 = nonempty(cfg.database.as_deref())
                .map(|s| s.parse::<u8>())
                .transpose()
                .map_err(|_| AppError::msg("Redis database must be an integer (0..15)"))?
                .unwrap_or(0);
            let auth = if user.is_empty() && pw.is_empty() {
                String::new()
            } else {
                format!("{}:{}@", url_enc(user), url_enc(pw))
            };
            // rediss:// negotiates TLS; "#insecure" skips cert verification.
            let (scheme, frag) = match ssl {
                None | Some(SslMode::Disable) => ("redis", ""),
                Some(SslMode::Require) => ("rediss", "#insecure"),
                Some(SslMode::VerifyCa) => {
                    return Err(AppError::msg(
                        "verify-ca TLS is not supported for Redis; choose verify-full or require",
                    ));
                }
                Some(SslMode::VerifyFull) => ("rediss", ""),
            };
            Ok(format!(
                "{}://{}{}:{}/{}{}",
                scheme, auth, host, port, db_idx, frag
            ))
        }
        DriverKind::Iotdb => {
            if !matches!(cfg.ssl_mode.as_deref().map(str::trim), None | Some("") | Some("disable")) {
                return Err(AppError::msg(
                    "IoTDB native RPC TLS is not configured by this client",
                ));
            }
            let (host, port) = addr_override.unwrap_or_else(|| {
                (
                    nonempty(cfg.host.as_deref()).unwrap_or("localhost"),
                    cfg.port.unwrap_or(6667),
                )
            });
            let host = parse_url_host(host, "IoTDB")?;
            let user = nonempty(cfg.username.as_deref())
                .ok_or_else(|| AppError::msg("IoTDB requires a username"))?;
            let password = cfg.password.as_deref().unwrap_or("");
            Ok(format!(
                "iotdb://{}:{}@{}:{}/",
                url_enc(user),
                url_enc(password),
                host,
                port
            ))
        }
        DriverKind::Mongodb => {
            let (host, port) = addr_override.unwrap_or_else(|| {
                (
                    nonempty(cfg.host.as_deref()).unwrap_or("localhost"),
                    cfg.port.unwrap_or(27017),
                )
            });
            if host.contains([',', '%']) {
                return Err(AppError::msg("Enter a single MongoDB host"));
            }
            // Parsing and re-rendering permits one hostname/IP only; an input
            // containing URI delimiters cannot inject extra seeds or options.
            let host = parse_url_host(host, "MongoDB")?;
            let auth_source = nonempty(cfg.database.as_deref()).unwrap_or("admin");
            let auth = match nonempty(cfg.username.as_deref()) {
                Some(user) => format!("{}:{}@", url_enc(user), url_enc(cfg.password.as_deref().unwrap_or(""))),
                None if cfg.password.as_deref().is_some_and(|pw| !pw.is_empty()) => {
                    return Err(AppError::msg("MongoDB password requires a username"));
                }
                None => String::new(),
            };
            let tls = match cfg.ssl_mode.as_deref().map(str::trim) {
                None | Some("") | Some("disable") => "",
                Some("verify-full") | Some("verify_full") => "&tls=true",
                _ => {
                    return Err(AppError::msg(
                        "MongoDB supports only TLS verify-full or disable in this client",
                    ));
                }
            };
            Ok(format!(
                "mongodb://{auth}{host}:{port}/?authSource={}{}",
                url_enc(auth_source), tls
            ))
        }
    }
}

/// sqlx URL for a filesystem path. Windows backslashes become `/`, drive
/// letters get the extra slash (`sqlite:///C:/…`) so the URL parser does not
/// treat `C` as a host, and `?`/`#` in the path are percent-encoded so they
/// cannot steal the query string.
fn sqlite_connect_url(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let drive_abs = normalized.len() >= 2
        && normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized.as_bytes()[1] == b':';
    let encoded = encode_sqlite_path(&normalized);
    if drive_abs {
        format!("sqlite:///{}?mode=rwc", encoded)
    } else {
        format!("sqlite://{}?mode=rwc", encoded)
    }
}

fn encode_sqlite_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for b in p.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b':' | b'.' | b'-' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn url_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConnectionConfig, DriverKind};

    fn base_cfg(driver: DriverKind) -> ConnectionConfig {
        ConnectionConfig {
            id: "id".into(),
            name: "name".into(),
            driver,
            host: None,
            port: None,
            database: None,
            username: None,
            file_path: None,
            color: None,
            pinned: false,
            group: None,
            ssl_mode: None,
            read_only: false,
            ssh: None,
            password: None,
        }
    }

    #[test]
    fn url_enc_preserves_ascii_safe() {
        assert_eq!(url_enc("abcXYZ_0-9.~"), "abcXYZ_0-9.~");
    }

    #[test]
    fn build_url_postgres_sslmode_require() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.username = Some("u".into());
        c.ssl_mode = Some("require".into());
        let url = build_url(&c).unwrap();
        assert!(url.ends_with("?sslmode=require"), "{url}");
    }

    #[test]
    fn build_url_mysql_sslmode_verify_full() {
        let mut c = base_cfg(DriverKind::Mysql);
        c.username = Some("u".into());
        c.ssl_mode = Some("verify-full".into());
        let url = build_url(&c).unwrap();
        assert!(url.ends_with("?ssl-mode=VERIFY_IDENTITY"), "{url}");
    }

    #[test]
    fn build_url_postgres_sslmode_verify_ca() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.username = Some("u".into());
        c.ssl_mode = Some("verify-ca".into());
        let url = build_url(&c).unwrap();
        assert!(url.ends_with("?sslmode=verify-ca"), "{url}");
    }

    #[test]
    fn build_url_mysql_sslmode_verify_ca() {
        let mut c = base_cfg(DriverKind::Mysql);
        c.username = Some("u".into());
        c.ssl_mode = Some("verify-ca".into());
        let url = build_url(&c).unwrap();
        assert!(url.ends_with("?ssl-mode=VERIFY_CA"), "{url}");
    }

    #[test]
    fn build_url_redis_require_uses_rediss_insecure() {
        let mut c = base_cfg(DriverKind::Redis);
        c.ssl_mode = Some("require".into());
        let url = build_url(&c).unwrap();
        assert!(url.starts_with("rediss://"), "{url}");
        assert!(url.ends_with("#insecure"), "{url}");
    }

    #[test]
    fn build_url_postgres_sslmode_disable_is_explicit() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.username = Some("u".into());
        c.ssl_mode = Some("disable".into());
        assert!(
            build_url(&c).unwrap().ends_with("?sslmode=disable"),
            "Postgres must not fall back to SQLx's default `prefer` mode"
        );
    }

    #[test]
    fn build_url_mysql_sslmode_disable_is_explicit() {
        let mut c = base_cfg(DriverKind::Mysql);
        c.username = Some("u".into());
        c.ssl_mode = Some("disable".into());
        assert!(
            build_url(&c).unwrap().ends_with("?ssl-mode=DISABLED"),
            "MySQL must not fall back to SQLx's default `PREFERRED` mode"
        );
    }

    #[test]
    fn build_url_tunnel_override_rejects_verify_full() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.username = Some("u".into());
        c.host = Some("db.internal".into());
        c.ssl_mode = Some("verify-full".into());
        let err = build_url_with(&c, Some(("127.0.0.1", 54321))).unwrap_err();
        assert!(err
            .to_string()
            .contains("cannot be used through an SSH tunnel"));
    }

    #[test]
    fn url_enc_encodes_special_bytes() {
        assert_eq!(url_enc("a@b"), "a%40b");
        assert_eq!(url_enc(":"), "%3A");
        assert_eq!(url_enc(" "), "%20");
    }

    #[test]
    fn build_url_sqlite_file_path() {
        let mut c = base_cfg(DriverKind::Sqlite);
        c.file_path = Some("/tmp/foo.db".into());
        let url = build_url(&c).unwrap();
        assert_eq!(url, "sqlite:///tmp/foo.db?mode=rwc");
    }

    #[test]
    fn build_url_sqlite_fallback_to_database() {
        let mut c = base_cfg(DriverKind::Sqlite);
        c.database = Some("/tmp/bar.db".into());
        let url = build_url(&c).unwrap();
        assert_eq!(url, "sqlite:///tmp/bar.db?mode=rwc");
    }

    #[test]
    fn build_url_sqlite_missing_path_errors() {
        let c = base_cfg(DriverKind::Sqlite);
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn build_url_sqlite_empty_path_errors() {
        let mut c = base_cfg(DriverKind::Sqlite);
        c.file_path = Some("".into());
        c.database = Some("   ".into());
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn sqlite_connect_url_windows_drive_and_backslashes() {
        assert_eq!(
            sqlite_connect_url(r"C:\Users\foo\bar.db"),
            "sqlite:///C:/Users/foo/bar.db?mode=rwc"
        );
        assert_eq!(
            sqlite_connect_url("C:/Users/foo/bar.db"),
            "sqlite:///C:/Users/foo/bar.db?mode=rwc"
        );
    }

    #[test]
    fn sqlite_connect_url_encodes_query_metachars() {
        assert_eq!(
            sqlite_connect_url("/tmp/foo?bar.db"),
            "sqlite:///tmp/foo%3Fbar.db?mode=rwc"
        );
    }

    #[test]
    fn build_url_postgres_empty_username_errors() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.username = Some("".into());
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn build_url_postgres_defaults() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.username = Some("me".into());
        assert_eq!(
            build_url(&c).unwrap(),
            "postgres://me:@localhost:5432/postgres"
        );
    }

    #[test]
    fn build_url_postgres_full() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.host = Some("db.example.com".into());
        c.port = Some(6543);
        c.database = Some("mydb".into());
        c.username = Some("me".into());
        c.password = Some("secret".into());
        let url = build_url(&c).unwrap();
        assert_eq!(url, "postgres://me:secret@db.example.com:6543/mydb");
    }

    #[test]
    fn build_url_postgres_url_encodes_username_specials() {
        let mut c = base_cfg(DriverKind::Postgres);
        c.username = Some("a@b".into());
        c.password = Some("p:w".into());
        let url = build_url(&c).unwrap();
        assert!(url.contains("a%40b"));
        assert!(url.contains("p%3Aw"));
    }

    #[test]
    fn build_url_postgres_missing_username_errors() {
        let c = base_cfg(DriverKind::Postgres);
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn build_url_mysql_defaults() {
        let mut c = base_cfg(DriverKind::Mysql);
        c.username = Some("root".into());
        assert_eq!(build_url(&c).unwrap(), "mysql://root:@localhost:3306/");
    }

    #[test]
    fn build_url_mysql_missing_username_errors() {
        let c = base_cfg(DriverKind::Mysql);
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn build_url_redis_defaults_no_auth() {
        let c = base_cfg(DriverKind::Redis);
        assert_eq!(build_url(&c).unwrap(), "redis://localhost:6379/0");
    }

    #[test]
    fn mongodb_accepts_one_endpoint_and_encodes_scram_options() {
        let mut c = base_cfg(DriverKind::Mongodb);
        assert_eq!(build_url(&c).unwrap(), "mongodb://localhost:27017/?authSource=admin");
        c.host = Some("::1".into());
        c.username = Some("u@db".into());
        c.password = Some("example#".into());
        c.database = Some("auth source".into());
        c.ssl_mode = Some("verify-full".into());
        assert_eq!(build_url(&c).unwrap(), "mongodb://u%40db:example%23@[::1]:27017/?authSource=auth%20source&tls=true");
        for invalid in ["one,two", "one%2Ctwo", "localhost/another", "user@localhost"] {
            c.host = Some(invalid.into());
            assert!(build_url(&c).is_err());
        }
    }

    #[test]
    fn mongodb_rejects_incomplete_credentials_and_unsupported_tls() {
        let mut c = base_cfg(DriverKind::Mongodb);
        c.password = Some("example".into());
        assert!(build_url(&c).is_err());
        c.password = None;
        for invalid in ["require", "verify-ca", "invalid"] {
            c.ssl_mode = Some(invalid.into());
            assert!(build_url(&c).is_err());
        }
    }

    #[test]
    fn build_url_iotdb_uses_native_rpc_default_port() {
        let mut c = base_cfg(DriverKind::Iotdb);
        c.username = Some("user".into());
        c.password = Some("example@/".into());
        assert_eq!(build_url(&c).unwrap(), "iotdb://user:example%40%2F@localhost:6667/");
        assert_eq!(
            build_url_with(&c, Some(("127.0.0.1", 45667))).unwrap(),
            "iotdb://user:example%40%2F@127.0.0.1:45667/"
        );
        c.host = Some("::1".into());
        assert!(build_url(&c).unwrap().ends_with("@[::1]:6667/"));
        c.host = Some("redirect@other.invalid".into());
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn build_url_mongodb_supports_tunnel_override_and_rejects_verify_full_over_tunnel() {
        let mut c = base_cfg(DriverKind::Mongodb);
        c.host = Some("mongo.internal".into());
        c.port = Some(27017);
        c.database = Some("admin".into());
        c.ssl_mode = Some("disable".into());
        assert_eq!(
            build_url_with(&c, Some(("127.0.0.1", 47017))).unwrap(),
            "mongodb://127.0.0.1:47017/?authSource=admin"
        );
        c.ssl_mode = Some("verify-full".into());
        let err = build_url_with(&c, Some(("127.0.0.1", 47017))).unwrap_err();
        assert!(err.to_string().contains("choose disable explicitly"));
    }

    #[test]
    fn build_url_iotdb_rejects_unimplemented_tls() {
        let mut c = base_cfg(DriverKind::Iotdb);
        c.ssl_mode = Some("require".into());
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn build_url_redis_password_only_legacy() {
        let mut c = base_cfg(DriverKind::Redis);
        c.password = Some("secret".into());
        // Legacy `requirepass`: empty user, password in URL userinfo.
        assert_eq!(build_url(&c).unwrap(), "redis://:secret@localhost:6379/0");
    }

    #[test]
    fn build_url_redis_acl_user_password_and_db() {
        let mut c = base_cfg(DriverKind::Redis);
        c.host = Some("cache.local".into());
        c.port = Some(6380);
        c.username = Some("acluser".into());
        c.password = Some("p@ss".into());
        c.database = Some("3".into());
        let url = build_url(&c).unwrap();
        assert_eq!(url, "redis://acluser:p%40ss@cache.local:6380/3");
    }

    #[test]
    fn build_url_redis_invalid_db_index_errors() {
        let mut c = base_cfg(DriverKind::Redis);
        c.database = Some("not-a-number".into());
        assert!(build_url(&c).is_err());
    }

    #[test]
    fn build_url_brackets_ipv6_and_rejects_host_injection_across_drivers() {
        for driver in [DriverKind::Postgres, DriverKind::Mysql, DriverKind::Redis] {
            let mut c = base_cfg(driver);
            c.username = Some("u".into());
            c.host = Some("::1".into());
            let url = build_url(&c).unwrap();
            assert!(url.contains("@[::1]:") || url.contains("://[::1]:"), "{driver:?}: {url}");

            c.host = Some("[::1]".into());
            let bracketed_url = build_url(&c).unwrap();
            assert_eq!(bracketed_url, url);
            assert_eq!(target_addr(&c).0, "::1");

            c.host = Some("pg_service_1".into());
            assert!(build_url(&c).is_ok(), "{driver:?} should allow underscore hostnames");

            for bad in [
                "db.local?sslmode=disable",
                "user@evil.local",
                "db.local/other",
                "db.local#frag",
                "db.local:5432",
            ] {
                c.host = Some(bad.into());
                assert!(build_url(&c).is_err(), "{driver:?} accepted invalid host {bad:?}");
            }
        }
    }
}

pub mod objects;

pub mod imports;

pub mod limits;

pub mod datagen;

pub mod monitor;

pub mod sql_script;
