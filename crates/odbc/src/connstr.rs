//! ODBC connection strings: `KEY=value;KEY={value with ; or }}};...`.

use sag_core::ConnectionConfig;

/// Splits a connection string into its `key=value` pairs (keys as written, values unescaped).
pub fn parse(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        // Key: up to '='.
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            chars.next();
            if c == '=' || c == ';' {
                if c == ';' {
                    key.clear();
                    continue;
                }
                break;
            }
            key.push(c);
        }
        let key = key.trim().to_string();
        if key.is_empty() && chars.peek().is_none() {
            break;
        }
        // Value: braced (with `}}` as an escaped brace) or up to ';'.
        let mut value = String::new();
        while chars.peek() == Some(&' ') {
            chars.next();
        }
        if chars.peek() == Some(&'{') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '}' {
                    if chars.peek() == Some(&'}') {
                        chars.next();
                        value.push('}');
                        continue;
                    }
                    break;
                }
                value.push(c);
            }
            // Skip to the separator.
            for c in chars.by_ref() {
                if c == ';' {
                    break;
                }
            }
        } else {
            for c in chars.by_ref() {
                if c == ';' {
                    break;
                }
                value.push(c);
            }
            value = value.trim_end().to_string();
        }
        if !key.is_empty() {
            out.push((key, value));
        }
        if chars.peek().is_none() {
            break;
        }
    }
    out
}

/// A value as it must appear in a connection string: braced when it contains `;`, braces, or edge spaces.
pub fn quote_value(v: &str) -> String {
    if v.contains([';', '{', '}']) || v.starts_with(' ') || v.ends_with(' ') {
        format!("{{{}}}", v.replace('}', "}}"))
    } else {
        v.to_string()
    }
}

fn has_key(pairs: &[(String, String)], names: &[&str]) -> bool {
    pairs.iter().any(|(k, _)| names.iter().any(|n| k.eq_ignore_ascii_case(n)))
}

/// The connection string for a config: `url` as is when it is a connection string (it contains `=`),
/// otherwise `DSN=url`; then `UID`/`PWD` from the config's user and password unless already present.
pub fn build(config: &ConnectionConfig) -> anyhow::Result<String> {
    let url = config.url.trim();
    if url.is_empty() {
        anyhow::bail!("enter a data source name (DSN) or an ODBC connection string");
    }
    let mut s = if url.contains('=') { url.to_string() } else { format!("DSN={}", quote_value(url)) };
    let pairs = parse(&s);
    let push = |s: &mut String, k: &str, v: &str| {
        if !s.trim_end().ends_with(';') {
            s.push(';');
        }
        s.push_str(k);
        s.push('=');
        s.push_str(&quote_value(v));
        s.push(';');
    };
    let user = config.user.trim();
    if !user.is_empty() && !has_key(&pairs, &["UID", "USER", "USERNAME"]) {
        push(&mut s, "UID", user);
    }
    if let Some(pw) = config.secrets.password.as_deref().filter(|p| !p.is_empty())
        && !has_key(&pairs, &["PWD", "PASSWORD"])
    {
        push(&mut s, "PWD", pw);
    }
    Ok(s)
}

/// The connection string with passwords replaced, for logs and the status bar.
pub fn redact(s: &str) -> String {
    parse(s)
        .into_iter()
        .map(|(k, v)| {
            let secret =
                ["PWD", "PASSWORD", "TOKEN", "SECRET", "ACCESSTOKEN"].iter().any(|n| k.eq_ignore_ascii_case(n));
            format!("{k}={}", if secret { "***".to_string() } else { quote_value(&v) })
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// The value of `key` in a connection string.
pub fn get(s: &str, key: &str) -> Option<String> {
    parse(s).into_iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sag_core::DbKind;

    fn cfg(url: &str, user: &str, pw: Option<&str>) -> ConnectionConfig {
        let mut c = ConnectionConfig::new(DbKind::Odbc);
        c.url = url.into();
        c.user = user.into();
        c.secrets.password = pw.map(str::to_string);
        c
    }

    #[test]
    fn dsn_names_become_dsn_pairs() {
        assert_eq!(build(&cfg("Sales", "", None)).unwrap(), "DSN=Sales");
        assert_eq!(build(&cfg(" Sales DB ", "bob", Some("pw"))).unwrap(), "DSN=Sales DB;UID=bob;PWD=pw;");
        assert!(build(&cfg("  ", "", None)).is_err());
    }

    #[test]
    fn connection_strings_get_credentials_appended_once() {
        assert_eq!(
            build(&cfg("Driver={PostgreSQL Unicode};Server=h;Database=d", "u", Some("p;w}"))).unwrap(),
            "Driver={PostgreSQL Unicode};Server=h;Database=d;UID=u;PWD={p;w}}};"
        );
        assert_eq!(build(&cfg("DSN=x;uid=a;", "u", Some("p"))).unwrap(), "DSN=x;uid=a;PWD=p;");
        assert_eq!(build(&cfg("DSN=x;Pwd=a", "u", Some("p"))).unwrap(), "DSN=x;Pwd=a;UID=u;");
        assert_eq!(build(&cfg("DSN=x;", "", Some(""))).unwrap(), "DSN=x;");
    }

    #[test]
    fn parses_braces_and_spaces() {
        let p = parse("Driver={SQL Server; v2};Server = host ; PWD={a}}b;c};X=1");
        assert_eq!(
            p,
            vec![
                ("Driver".into(), "SQL Server; v2".into()),
                ("Server".into(), "host".into()),
                ("PWD".into(), "a}b;c".into()),
                ("X".into(), "1".into()),
            ]
        );
        assert_eq!(redact("DSN=a;PWD={x;y}"), "DSN=a;PWD=***");
        assert_eq!(get("dsn=a;Database=b", "DATABASE").as_deref(), Some("b"));
        // Round trip through quoting.
        for v in ["plain", "a;b", "{x}", " lead", "}}"] {
            assert_eq!(parse(&format!("K={}", quote_value(v))), vec![("K".to_string(), v.to_string())]);
        }
    }
}
