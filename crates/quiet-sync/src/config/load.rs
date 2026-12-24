use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use toml::Value;

use super::{ConfigError, RawConfig};

pub(super) fn parse(
    text: &str,
    file: &Path,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<RawConfig, ConfigError> {
    let mut document = toml::from_str::<Value>(text).map_err(|error| {
        let offset = error.span().map_or(0, |span| span.start);
        let before = &text[..text.floor_char_boundary(offset)];
        ConfigError::Syntax {
            file: file.to_owned(),
            line: before.matches('\n').count() + 1,
            column: before.rsplit('\n').next().unwrap_or("").chars().count() + 1,
        }
    })?;
    expand(&mut document, "", &lookup)?;
    // Serde's full diagnostics may include the original input or an interpolated secret.
    serde_path_to_error::deserialize(document).map_err(|error| {
        let message = error.inner().message();
        let reason = if message.starts_with("unknown field") {
            "unknown configuration field"
        } else if message.starts_with("unknown variant") {
            "unsupported value"
        } else {
            "invalid value or type"
        };
        ConfigError::field(error.path().to_string(), reason)
    })
}

fn expand(
    value: &mut Value,
    path: &str,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    match value {
        Value::String(text) if text.contains('$') => *text = interpolate(text, path, lookup)?,
        // TOML dates can deserialize as strings and Serde accepts positional arrays for structs.
        Value::Datetime(_) => return Err(ConfigError::field(path, "unexpected date or time")),
        Value::Array(values) => {
            if !matches!(
                path,
                "auth.providers" | "server.allowed_origins" | "server.trusted_proxies"
            ) && !path.ends_with(".scopes")
            {
                return Err(ConfigError::field(path, "unexpected array"));
            }
            for (index, item) in values.iter_mut().enumerate() {
                expand(item, &format!("{path}[{index}]"), lookup)?;
            }
        }
        Value::Table(fields) => {
            let provider = path.starts_with("auth.providers[") && path.ends_with(']');
            if path.contains('.') && !provider && !matches!(path, "auth.password" | "data.history")
            {
                return Err(ConfigError::field(path, "unexpected table"));
            }
            let disabled =
                provider && fields.get("enabled").and_then(Value::as_bool) == Some(false);
            for (key, item) in fields.iter_mut() {
                if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    return Err(ConfigError::field(path, "invalid configuration key"));
                }
                if disabled
                    && item.is_str()
                    && matches!(
                        key.as_str(),
                        "client_id"
                            | "client_secret"
                            | "issuer"
                            | "authorization_url"
                            | "token_url"
                            | "userinfo_url"
                    )
                {
                    continue;
                }
                let field = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                expand(item, &field, lookup)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn interpolate(
    mut input: &str,
    path: &str,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<String, ConfigError> {
    let mut output = String::with_capacity(input.len());
    while let Some((prefix, rest)) = input.split_once('$') {
        output.push_str(prefix);
        if let Some(variable) = rest.strip_prefix('{') {
            let invalid = || ConfigError::field(path, "invalid environment variable placeholder");
            let (name, tail) = variable.split_once('}').ok_or_else(invalid)?;
            if name.is_empty()
                || name.starts_with(|c: char| c.is_ascii_digit())
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(invalid());
            }
            let value = lookup(name).ok_or_else(|| ConfigError::Environment {
                path: path.to_owned(),
                name: name.to_owned(),
            })?;
            output.push_str(&value);
            input = tail;
        } else {
            output.push('$');
            input = rest.strip_prefix('$').unwrap_or(rest);
        }
    }
    output.push_str(input);
    Ok(output)
}

// Resolve existing symlinks before processing "..", including when the final directory doesn't exist yet.
pub(super) fn resolve_path(base: &Path, value: &str, field: &str) -> Result<PathBuf, ConfigError> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(ConfigError::field(field, "expected a nonempty path"));
    }
    let invalid = || ConfigError::field(field, "cannot resolve path");
    let mut result = PathBuf::new();
    for part in base.join(value).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            Component::Normal(name) => {
                result.push(name);
                match fs::symlink_metadata(&result) {
                    Ok(meta) if meta.is_symlink() => {
                        result = fs::canonicalize(&result).map_err(|_| invalid())?
                    }
                    Err(error) if error.kind() != ErrorKind::NotFound => return Err(invalid()),
                    _ => {}
                }
            }
            _ => result.push(part),
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolation_is_a_single_pass_on_parsed_values() {
        let lookup = |name: &str| match name {
            "A" => Some("line one\"\n${B}".into()),
            "B" => Some("two".into()),
            _ => None,
        };
        assert_eq!(
            interpolate("☁ ${A} $$$$ $${B} ${B}!", "test", &lookup).unwrap(),
            "☁ line one\"\n${B} $$ ${B} two!"
        );
        for bad in ["${}", "${A", "${1X}", "${X-X}", "${名}"] {
            assert!(matches!(
                interpolate(bad, "test", &lookup),
                Err(ConfigError::Field { .. })
            ));
        }
    }

    #[test]
    fn array_values_expand_and_integer_fields_stay_typed() {
        let lookup = |name: &str| match name {
            "HOST" => Some("app.quiet.md".to_owned()),
            "CAP" => Some("25".to_owned()),
            _ => None,
        };
        let input = r#"
            [server]
            public_url = "https://sync.example.org"
            allowed_origins = ["https://${HOST}"]
            [data]
            default_quota = "${CAP}MB"
        "#;
        let raw = parse(input, Path::new("config.toml"), lookup).unwrap();
        let server = raw
            .server
            .validate(Path::new("."), &raw.observability)
            .unwrap();
        assert_eq!(server.allowed_origins[0].as_str(), "https://app.quiet.md/");
        assert_eq!(raw.data.validate().unwrap().default_quota, Some(25_000_000));
        assert!(
            parse(
                "database.pool_size = '${CAP}'",
                Path::new("config.toml"),
                lookup
            )
            .is_err()
        );
    }
}
