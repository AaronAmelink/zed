use std::collections::{BTreeMap, HashSet};

use anyhow::{Context as _, Result, bail, ensure};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseKind {
    Postgres,
    MySql,
    Sqlite,
    Mongo,
    S3,
}

impl DatabaseKind {
    /// The kind that the scheme of `url` stands for, if it is a supported one.
    pub fn from_url(url: &str) -> Option<Self> {
        let (scheme, _) = url.split_once(':')?;
        match scheme {
            "postgres" | "postgresql" => Some(DatabaseKind::Postgres),
            "mysql" | "mariadb" => Some(DatabaseKind::MySql),
            "sqlite" => Some(DatabaseKind::Sqlite),
            "mongodb" | "mongodb+srv" => Some(DatabaseKind::Mongo),
            "s3" => Some(DatabaseKind::S3),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DatabaseKind::Postgres => "PostgreSQL",
            DatabaseKind::MySql => "MySQL",
            DatabaseKind::Sqlite => "SQLite",
            DatabaseKind::Mongo => "MongoDB",
            DatabaseKind::S3 => "S3",
        }
    }
}

/// A color that marks a connection, to tell it apart from the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionColor {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl ConnectionColor {
    pub const ALL: [Self; 6] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
        }
    }
}

/// `Debug` is deliberately not derived, because `url` may contain a password.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionConfig {
    pub name: String,
    pub url: String,
    #[serde(default = "read_only_by_default", skip_serializing_if = "is_true")]
    pub read_only: bool,
    /// S3 only. The id of an access key. Its secret is kept in the system keychain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<String>,
    /// S3 only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// S3 only. Set this for S3-compatible services such as MinIO.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// S3 only. The AWS profile to take credentials from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<ConnectionColor>,
    /// Ask before running statements that write.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirm_writes: bool,
}

fn read_only_by_default() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl ConnectionConfig {
    pub fn kind(&self) -> Result<DatabaseKind> {
        if let Some(kind) = DatabaseKind::from_url(&self.url) {
            return Ok(kind);
        }
        let (scheme, _) = self
            .url
            .split_once(':')
            .with_context(|| format!("the url of connection {:?} has no scheme", self.name))?;
        bail!(
            "connection {:?} has unsupported url scheme {scheme:?}",
            self.name
        )
    }

    /// Whether a password could be supplied separately from the url.
    pub fn accepts_password(&self) -> bool {
        match self.kind() {
            Ok(DatabaseKind::Postgres | DatabaseKind::MySql) => {
                Url::parse(&self.url).is_ok_and(|url| url.password().is_none())
            }
            Ok(DatabaseKind::Mongo) => self
                .mongo_user_info()
                .is_some_and(|user_info| !user_info.contains(':')),
            Ok(DatabaseKind::S3) => self.access_key_id.is_some(),
            Ok(DatabaseKind::Sqlite) | Err(_) => false,
        }
    }

    /// Why the access key of an S3 connection can't be used, if it can't.
    pub fn access_key_problem(&self) -> Option<&'static str> {
        let access_key_id = self.access_key_id.as_deref()?;
        if !matches!(self.kind(), Ok(DatabaseKind::S3)) {
            None
        } else if self.profile.is_some() {
            Some("Use either an access key or a profile")
        } else if access_key_id.starts_with("ASIA") {
            Some("Temporary keys also need a session token. Use an AWS profile for them.")
        } else {
            None
        }
    }

    fn trim_access_key_id(&mut self) {
        self.access_key_id = self
            .access_key_id
            .take()
            .map(|access_key_id| access_key_id.trim().to_string())
            .filter(|access_key_id| !access_key_id.is_empty());
    }

    // MongoDB urls can list several hosts, which `Url` rejects.
    fn mongo_user_info(&self) -> Option<&str> {
        let (_, rest) = self.url.split_once("://")?;
        let authority = rest.split(['/', '?']).next()?;
        let (user_info, _) = authority.rsplit_once('@')?;
        Some(user_info)
    }
}

/// Checks that `url` is complete enough to connect with. The errors never quote the url.
pub fn validate_url(url: &str) -> Result<()> {
    let kind = DatabaseKind::from_url(url).context(
        "the url must start with postgres://, mysql://, mongodb://, mongodb+srv://, sqlite: or s3://",
    )?;
    match kind {
        DatabaseKind::Postgres | DatabaseKind::MySql => {
            ensure!(
                url.contains("://"),
                "the url is missing \"//\" after its scheme"
            );
            Url::parse(url).context("invalid url")?;
        }
        DatabaseKind::Mongo => {
            // The parse error can quote parts of the url, so it is left out.
            ensure!(
                mongodb::options::ConnectionString::parse(url).is_ok(),
                "invalid MongoDB url"
            );
        }
        DatabaseKind::Sqlite => {
            let path = url.trim_start_matches("sqlite:").trim_start_matches("//");
            ensure!(!path.is_empty(), "the url has no file path");
        }
        DatabaseKind::S3 => {
            let location = url
                .strip_prefix("s3://")
                .context("the url must start with s3://")?;
            // Secret keys can contain "/", which leaves only "id:start-of-secret" before it.
            ensure!(
                !location
                    .split('/')
                    .next()
                    .unwrap_or_default()
                    .contains(['@', ':']),
                "S3 urls can't contain credentials; use the access key fields"
            );
        }
    }
    Ok(())
}

/// Splits the password out of a PostgreSQL, MySQL or MongoDB url, percent-decoded.
/// The rest of the url is returned exactly as it was.
pub fn take_url_password(url: &str) -> Result<(String, Option<String>)> {
    let kind = DatabaseKind::from_url(url);
    let (
        Some(kind @ (DatabaseKind::Postgres | DatabaseKind::MySql | DatabaseKind::Mongo)),
        Some((scheme, rest)),
    ) = (kind, url.split_once("://"))
    else {
        return Ok((url.to_string(), None));
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, remainder) = rest.split_at(authority_end);
    // An unencoded "/", "?" or "#" in a password ends the authority early, which would leave
    // the password in the url.
    ensure!(
        !(authority.contains(':') && remainder.contains('@')),
        "percent-encode special characters in the url (\"@\" is %40, \"/\" is %2F, \"?\" is %3F, \"#\" is %23)"
    );

    let mut password = None;
    let authority = match authority.rsplit_once('@') {
        Some((user_info, hosts)) => match user_info.split_once(':') {
            Some((user, encoded_password)) => {
                password = Some(decode(encoded_password)?);
                if user.is_empty() {
                    hosts.to_string()
                } else {
                    format!("{user}@{hosts}")
                }
            }
            None => authority.to_string(),
        },
        None => authority.to_string(),
    };

    let mut remainder = remainder.to_string();
    if kind != DatabaseKind::Mongo
        && let Some((path, query)) = remainder.split_once('?')
    {
        let (query, fragment) = match query.find('#') {
            Some(index) => query.split_at(index),
            None => (query, ""),
        };
        let mut kept = Vec::new();
        for parameter in query.split('&') {
            match parameter.split_once('=') {
                Some((key, value)) if decode(key)? == "password" => {
                    password = Some(decode(value)?);
                }
                _ => kept.push(parameter),
            }
        }
        if kept.len() < query.split('&').count() {
            let separator = if kept.is_empty() { "" } else { "?" };
            remainder = format!("{path}{separator}{}{fragment}", kept.join("&"));
        }
    }

    Ok((
        format!("{scheme}://{authority}{remainder}"),
        password.filter(|password| !password.is_empty()),
    ))
}

fn decode(encoded: &str) -> Result<String> {
    Ok(percent_decode_str(encoded)
        .decode_utf8()
        .context("the url has a part that is not valid UTF-8")?
        .into_owned())
}

/// The contents of the user's `databases.json`.
#[derive(Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectionsFile {
    /// Connections shown in every project.
    pub connections: Vec<ConnectionConfig>,
    /// Connections shown only in the project at the given path.
    pub projects: BTreeMap<String, Vec<ConnectionConfig>>,
}

impl ConnectionsFile {
    pub fn parse(text: &str) -> Result<Self> {
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let mut file: Self = serde_json_lenient::from_str(text)?;
        for group in file.projects.values_mut().chain([&mut file.connections]) {
            let mut names = HashSet::new();
            for connection in group {
                connection.trim_access_key_id();
                ensure!(
                    names.insert(connection.name.as_str()),
                    "connection name {:?} is used twice in the same list",
                    connection.name
                );
                connection.kind()?;
                if let Some(problem) = connection.access_key_problem() {
                    bail!("connection {:?}: {problem}", connection.name);
                }
            }
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> ConnectionConfig {
        ConnectionConfig {
            name: "test".into(),
            url: url.into(),
            read_only: true,
            access_key_id: None,
            region: None,
            endpoint: None,
            profile: None,
            color: None,
            confirm_writes: false,
        }
    }

    #[test]
    fn test_parse_connections_file() {
        let file = ConnectionsFile::parse(
            r#"{
                // Comments and trailing commas are allowed.
                "connections": [{ "name": "local", "url": "postgres://me@localhost/app" }],
                "projects": {
                    "~/code/shop": [
                        { "name": "local", "url": "mysql://root@localhost/shop", "read_only": false },
                        { "name": "events", "url": "mongodb://localhost/events" },
                    ],
                },
            }"#,
        )
        .unwrap();

        assert!(file.connections[0].read_only);
        let shop = &file.projects["~/code/shop"];
        assert_eq!(shop.len(), 2);
        assert!(!shop[0].read_only);
        assert!(matches!(shop[1].kind(), Ok(DatabaseKind::Mongo)));
        assert!(ConnectionsFile::parse("").unwrap().connections.is_empty());
    }

    #[test]
    fn test_parse_rejects_invalid_connections() {
        for (text, message) in [
            (
                r#"{ "connections": [{ "name": "a", "url": "redis://localhost" }] }"#,
                "unsupported url scheme",
            ),
            (
                r#"{ "connections": [
                    { "name": "a", "url": "sqlite:a.db" },
                    { "name": "a", "url": "sqlite:b.db" }
                ] }"#,
                "used twice",
            ),
            (
                r#"{ "connections": [{ "name": "a", "url": "sqlite:a.db", "readonly": false }] }"#,
                "unknown field",
            ),
        ] {
            let error = ConnectionsFile::parse(text).err().expect("should fail");
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn test_accepts_password() {
        assert!(config("postgres://me@localhost/app").accepts_password());
        assert!(!config("postgres://me:secret@localhost/app").accepts_password());
        assert!(config("mongodb://me@one:27017,two:27017/app").accepts_password());
        assert!(!config("mongodb://me:secret@one:27017,two:27017/app").accepts_password());
        assert!(!config("mongodb://localhost/app").accepts_password());
        assert!(!config("sqlite:app.db").accepts_password());
        assert!(!config("s3://bucket").accepts_password());
        let mut with_access_key = config("s3://bucket");
        with_access_key.access_key_id = Some("AKIAEXAMPLE".into());
        assert!(with_access_key.accepts_password());
    }

    #[test]
    fn test_parse_access_keys() {
        let parse = |fields: &str| {
            ConnectionsFile::parse(&format!(
                r#"{{ "connections": [{{ "name": "a", "url": "s3://bucket"{fields} }}] }}"#
            ))
        };
        let access_key_id = |fields| {
            let file = parse(fields).ok().expect("should parse");
            file.connections[0].access_key_id.clone()
        };
        assert_eq!(access_key_id(""), None);
        assert_eq!(access_key_id(r#", "access_key_id": "  ""#), None);
        assert_eq!(
            access_key_id(r#", "access_key_id": " AKIAEXAMPLE ""#).as_deref(),
            Some("AKIAEXAMPLE")
        );

        for (fields, message) in [
            (
                r#", "access_key_id": "AKIAEXAMPLE", "profile": "work""#,
                "Use either an access key or a profile",
            ),
            (
                r#", "access_key_id": " ASIAEXAMPLE""#,
                "Temporary keys also need a session token",
            ),
            (r#", "secret_access_key": "do-not-quote""#, "unknown field"),
        ] {
            let error = parse(fields).err().expect("should fail").to_string();
            assert!(error.contains(message), "{error}");
            assert!(!error.contains("do-not-quote"), "{error}");
        }
    }

    #[test]
    fn test_serialization_omits_defaults() {
        let mut connection = config("sqlite:app.db");
        assert_eq!(
            serde_json::to_string(&connection).unwrap(),
            r#"{"name":"test","url":"sqlite:app.db"}"#
        );
        connection.read_only = false;
        connection.color = Some(ConnectionColor::Red);
        connection.confirm_writes = true;
        assert_eq!(
            serde_json::to_string(&connection).unwrap(),
            r#"{"name":"test","url":"sqlite:app.db","read_only":false,"color":"red","confirm_writes":true}"#
        );
    }

    #[test]
    fn test_take_url_password() {
        for (url, without_password, password) in [
            (
                "postgres://me:p%40ss%3Aw@host:5432/app?sslmode=require",
                "postgres://me@host:5432/app?sslmode=require",
                Some("p@ss:w"),
            ),
            (
                "postgres://me:a@b@host/app",
                "postgres://me@host/app",
                Some("a@b"),
            ),
            (
                "mysql://:secret@host/app",
                "mysql://host/app",
                Some("secret"),
            ),
            ("mysql://me:@host/app", "mysql://me@host/app", None),
            (
                "mongodb://me:secret@one:27017,two:27017/app?replicaSet=rs",
                "mongodb://me@one:27017,two:27017/app?replicaSet=rs",
                Some("secret"),
            ),
            (
                "mongodb+srv://me:secret@cluster.example.com",
                "mongodb+srv://me@cluster.example.com",
                Some("secret"),
            ),
            (
                "postgres://host/app?user=me&password=a%26b&sslmode=require",
                "postgres://host/app?user=me&sslmode=require",
                Some("a&b"),
            ),
            (
                "postgres://me@host/app?password=secret",
                "postgres://me@host/app",
                Some("secret"),
            ),
            (
                "postgres://me@host:5432/app",
                "postgres://me@host:5432/app",
                None,
            ),
            ("sqlite:a:b@c.db", "sqlite:a:b@c.db", None),
        ] {
            let (stripped, taken) = take_url_password(url).unwrap();
            assert_eq!(stripped, without_password);
            assert_eq!(taken.as_deref(), password);
        }
        for url in [
            "postgres://me:12/34@host/app",
            "postgres://me:se?cret@host/app",
            "mongodb://me:se#cret@host/app",
        ] {
            assert!(take_url_password(url).is_err(), "{url}");
        }
    }

    #[test]
    fn test_validate_url() {
        for url in [
            "postgres://localhost",
            "mysql://me@host:3306/app",
            "mongodb://me@one:27017,two:27017/app",
            "sqlite:app.db",
            "s3://",
            "s3://bucket/prefix",
        ] {
            validate_url(url).unwrap();
        }
        for url in [
            "",
            "localhost",
            "redis://localhost",
            "postgres:localhost",
            "postgres://host:port",
            "mongodb://",
            "sqlite:",
            "s3://key:secret@bucket",
            "s3://key:sec/ret@bucket",
        ] {
            assert!(validate_url(url).is_err(), "{url}");
        }
    }
}
