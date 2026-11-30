//! Rustc dep-info has separate escaping rules for paths and environment values.
use color_eyre::eyre::{self, bail};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use syn::LitStr;

const ENV: &[u8] = b"# env-dep:";

fn unescape_env(value: &[u8]) -> eyre::Result<Vec<u8>> {
    let mut bytes = value.iter().copied();
    let mut result = Vec::new();
    while let Some(byte) = bytes.next() {
        result.push(match byte {
            b'\\' => match bytes.next() {
                Some(b'\\') => b'\\',
                Some(b'n') => b'\n',
                Some(b'r') => b'\r',
                _ => bail!("invalid rustc env-dep escape"),
            },
            byte => byte,
        });
    }
    Ok(result)
}

pub(super) struct EnvironmentDependency {
    pub(super) name: Vec<u8>,
    pub(super) value: Option<Vec<u8>>,
}

pub(super) fn environment(line: &[u8]) -> eyre::Result<Option<EnvironmentDependency>> {
    let Some(body) = line.strip_prefix(ENV) else {
        return Ok(None);
    };
    let mut parts = body.splitn(2, |b| *b == b'=');
    let name = unescape_env(parts.next().unwrap_or_default())?;
    let value = parts.next().map(unescape_env).transpose()?;
    Ok(Some(EnvironmentDependency { name, value }))
}

fn escape_env(value: &[u8], output: &mut Vec<u8>) {
    for byte in value {
        match byte {
            b'\\' => output.extend(b"\\\\"),
            b'\n' => output.extend(b"\\n"),
            b'\r' => output.extend(b"\\r"),
            _ => output.push(*byte),
        }
    }
}

fn paths(mut input: &[u8]) -> Vec<Vec<u8>> {
    let mut paths = Vec::new();
    let mut path = Vec::new();
    while let Some((&byte, rest)) = input.split_first() {
        input = rest;
        match byte {
            // rustc escapes spaces and leaves other path bytes literal.
            b'\\' if input.starts_with(b" ") => {
                path.push(b' ');
                input = &input[1..];
            }
            b' ' | b'\t' if !path.is_empty() => paths.push(std::mem::take(&mut path)),
            b' ' | b'\t' => {}
            _ => path.push(byte),
        }
    }
    if !path.is_empty() {
        paths.push(path);
    }
    paths
}

fn prerequisites(contents: &[u8]) -> impl Iterator<Item = &[u8]> {
    contents
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.starts_with(b"#") && !line.windows(2).any(|pair| pair == b": "))
        .filter_map(|line| line.strip_suffix(b":"))
}

pub(super) fn out_dir_is_include_only(
    contents: &[u8],
    resolve: impl Fn(&Path) -> eyre::Result<Vec<u8>>,
) -> eyre::Result<bool> {
    let mut found = false;
    for file in prerequisites(contents).flat_map(paths) {
        let file = Path::new(OsStr::from_bytes(&file));
        let bytes = resolve(file)?;
        if file.extension() == Some(OsStr::new("rs")) {
            let source = std::str::from_utf8(&bytes)
                .map_err(|_| eyre::eyre!("rustc source input is not UTF-8"))?;
            let source = source.strip_prefix('\u{feff}').unwrap_or(source);
            let tokens = source
                .parse::<TokenStream>()
                .map_err(|_| eyre::eyre!("could not tokenize rustc source input"))?;
            inspect_out_dir(tokens, &mut found)?;
        } else if let Ok(source) = std::str::from_utf8(&bytes) {
            let source = source.strip_prefix('\u{feff}').unwrap_or(source);
            match source.parse::<TokenStream>() {
                Ok(tokens) => inspect_out_dir(tokens, &mut found)?,
                Err(_)
                    if source.contains("OUT_DIR")
                        || source.contains("option_env")
                        || source.contains("env!")
                        || source.contains("env ") =>
                {
                    bail!("non-rs prerequisite could not be tokenized safely for OUT_DIR check");
                }
                Err(_) => {}
            }
        }
    }
    Ok(found)
}

fn inspect_out_dir(tokens: TokenStream, found: &mut bool) -> eyre::Result<()> {
    fn call(tokens: &[TokenTree], names: &[&str]) -> Option<TokenStream> {
        let [
            TokenTree::Ident(name),
            TokenTree::Punct(bang),
            TokenTree::Group(args),
        ] = tokens
        else {
            return None;
        };
        (names.iter().any(|expected| name == expected)
            && bang.as_char() == '!'
            && args.delimiter() == Delimiter::Parenthesis)
            .then(|| args.stream())
    }

    fn string(token: &TokenTree) -> Option<String> {
        if let TokenTree::Literal(literal) = token {
            return syn::parse2::<LitStr>(TokenTree::Literal(literal.clone()).into())
                .ok()
                .map(|text| text.value());
        }
        None
    }

    fn env_macro(tokens: &[TokenTree]) -> Option<TokenStream> {
        let [
            TokenTree::Ident(name),
            TokenTree::Punct(bang),
            TokenTree::Group(args),
        ] = tokens
        else {
            return None;
        };
        let raw = name.to_string();
        let bare = raw.strip_prefix("r#").unwrap_or(&raw);
        (matches!(bare, "env" | "option_env") && bang.as_char() == '!').then(|| args.stream())
    }

    fn valid_other_env_args(stream: TokenStream) -> bool {
        let args: Vec<_> = stream.into_iter().collect();
        let check_name =
            |token: &TokenTree| string(token).is_some_and(|text| !text.contains("OUT_DIR"));
        match args.as_slice() {
            [first] => check_name(first),
            [first, TokenTree::Punct(comma)] => comma.as_char() == ',' && check_name(first),
            [first, TokenTree::Punct(comma), message] => {
                comma.as_char() == ',' && check_name(first) && check_name(message)
            }
            [
                first,
                TokenTree::Punct(comma),
                message,
                TokenTree::Punct(trailing),
            ] => {
                comma.as_char() == ','
                    && trailing.as_char() == ','
                    && check_name(first)
                    && check_name(message)
            }
            _ => false,
        }
    }

    fn include(tokens: &[TokenTree]) -> bool {
        let Some(args) = call(tokens, &["include", "include_str", "include_bytes"]) else {
            return false;
        };
        let Some(concat) = call(&args.into_iter().collect::<Vec<_>>(), &["concat"]) else {
            return false;
        };
        let concat: Vec<_> = concat.into_iter().collect();
        let [env @ .., TokenTree::Punct(comma), suffix] = concat.as_slice() else {
            return false;
        };
        if comma.as_char() != ',' || string(suffix).is_none_or(|text| text.contains("OUT_DIR")) {
            return false;
        }
        let Some(env) = call(env, &["env"]) else {
            return false;
        };
        let env: Vec<_> = env.into_iter().collect();
        matches!(env.as_slice(), [name] if string(name).as_deref() == Some("OUT_DIR"))
    }

    let tokens: Vec<_> = tokens.into_iter().collect();
    let mut rest = tokens.as_slice();
    while let [token, tail @ ..] = rest {
        if rest.get(..3).is_some_and(include) {
            *found = true;
            rest = &rest[3..];
            continue;
        }
        if let Some(env_args) = rest.get(..3).and_then(env_macro) {
            if !valid_other_env_args(env_args) {
                bail!("env! or option_env! requires a non-OUT_DIR string literal");
            }
            rest = &rest[3..];
            continue;
        }
        match token {
            TokenTree::Group(group) => inspect_out_dir(group.stream(), found)?,
            TokenTree::Ident(name) if name == "OUT_DIR" || name == "r#OUT_DIR" => {
                bail!("OUT_DIR appears outside a supported include call");
            }
            TokenTree::Literal(literal)
                if literal.to_string().contains("OUT_DIR")
                    || string(token).is_some_and(|text| text.contains("OUT_DIR")) =>
            {
                bail!("OUT_DIR appears outside a supported include call");
            }
            _ => {}
        }
        rest = tail;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Dialect {
    Cargo,
    Make,
}

fn escape_path(path: &[u8], dialect: Dialect, output: &mut Vec<u8>) {
    let mut slashes = 0;
    for &byte in path {
        if byte == b'\\' {
            slashes += 1;
            continue;
        }
        // Make interprets a run of backslashes before a delimiter in pairs.
        // A backslash before an ordinary filename character is literal.
        let make = matches!(dialect, Dialect::Make);
        if make && matches!(byte, b' ' | b'\t' | b'#' | b':') {
            slashes *= 2;
        }
        output.extend(std::iter::repeat_n(b'\\', slashes));
        slashes = 0;
        match byte {
            b' ' => output.push(b'\\'),
            b'\t' | b'#' | b':' if make => output.push(b'\\'),
            b'$' if make => output.push(b'$'),
            _ => {}
        }
        output.push(byte);
    }
    if matches!(dialect, Dialect::Make) {
        slashes *= 2;
    }
    output.extend(std::iter::repeat_n(b'\\', slashes));
}

pub(super) fn rewrite(contents: &[u8], path: impl Fn(&[u8]) -> Vec<u8>) -> eyre::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut first_rule = true;
    // Rustc emits a phony rule for every prerequisite, in the same order.
    // The phony rule ends at a colon, so a literal trailing backslash is
    // distinguishable from a space escape even when the main rule is ambiguous.
    let prerequisites: Vec<_> = prerequisites(contents).collect();
    let raw_prerequisites = prerequisites.join(&b' ');
    for line in contents.split_inclusive(|b| *b == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        if let Some(value) = body.strip_prefix(b"# env-dep:OUT_DIR=") {
            output.extend(b"# env-dep:OUT_DIR=");
            escape_env(&path(&unescape_env(value)?), &mut output);
        } else if body.starts_with(b"# checksum:") {
            let mut fields = body.splitn(3, |b| *b == b' ');
            if let (Some(hash), Some(size), Some(file)) =
                (fields.next(), fields.next(), fields.next())
            {
                output.extend([hash, b" ", size, b" ", &path(file)].concat());
            } else {
                output.extend(body);
            }
        } else if !body.starts_with(b"#")
            && let Some((target, dependencies)) = body
                .windows(2)
                .position(|pair| pair == b": ")
                .map(|index| (&body[..index], Some(&body[index + 2..])))
                .or_else(|| body.strip_suffix(b":").map(|target| (target, None)))
        {
            let target = if dependencies.is_some() {
                // Rustc writes the left-hand side of a dependency rule verbatim.
                path(target)
            } else {
                path(&paths(target).into_iter().next().unwrap_or_default())
            };
            let mut deps = match dependencies {
                Some(dependencies) if dependencies == raw_prerequisites => prerequisites
                    .iter()
                    .map(|file| path(&paths(file).into_iter().next().unwrap_or_default()))
                    .collect(),
                Some(dependencies) => paths(dependencies).iter().map(|file| path(file)).collect(),
                None => Vec::new(),
            };
            // Put a trailing backslash last so Cargo's space-only parser
            // cannot consume its separator. Make can encode either order.
            deps.sort_by_key(|file| file.ends_with(b"\\"));
            let rule = |dialect| {
                let mut rule = Vec::new();
                escape_path(&target, dialect, &mut rule);
                rule.push(b':');
                for file in &deps {
                    rule.push(b' ');
                    escape_path(file, dialect, &mut rule);
                }
                if dependencies.is_some() && deps.is_empty() {
                    rule.push(b' ');
                }
                rule
            };
            let make = rule(Dialect::Make);
            if dependencies.is_some() && first_rule {
                // Cargo reads the first ": " line using rustc's space-only
                // escaping. Make ignores this comment and reads the full rule.
                let cargo = rule(Dialect::Cargo);
                if cargo != make {
                    output.extend(b"# ");
                    output.extend_from_slice(&cargo);
                    output.push(b'\n');
                    if cargo.ends_with(b"\\") {
                        // Make continues a comment ending in backslash onto
                        // the following line. Leave a blank continuation line.
                        output.push(b'\n');
                    }
                }
                first_rule = false;
            }
            output.extend(make);
        } else {
            output.extend(body);
        }
        if line.ends_with(b"\n") {
            output.push(b'\n');
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_dir_dep_info_requires_only_literal_include_calls() {
        let deps = b"crate.d: src.rs /generated/source\\ file.rs /generated/extra.inc /generated/blob.bin\n\nsrc.rs:\n/generated/source\\ file.rs:\n/generated/extra.inc:\n/generated/blob.bin:\n# env-dep:OUT_DIR=/generated\n";
        let valid = r#"include!(concat!(env!("OUT_DIR"), "/source file.rs")); const V: &str = env!("CARGO_PKG_VERSION");"#;
        for generated in [
            r#"const N: usize = env!("OUT_DIR").len();"#,
            r#"const N: usize = env!(concat!("OUT_", "DIR")).len();"#,
            r#"const P: Option<&str> = option_env!(concat!("OUT_", "DIR"));"#,
            r#"const P: Option<&str> = option_env!(r"OUT_DIR");"#,
            r#"const P: &str = env!("OUT_\x44IR");"#,
            r#"other!(env!("OUT_DIR"));"#,
        ] {
            assert!(
                out_dir_is_include_only(deps, |path| {
                    Ok(if path == Path::new("src.rs") {
                        valid.as_bytes().to_vec()
                    } else if path == Path::new("/generated/blob.bin") {
                        vec![0xff, 0x00, 0xfe]
                    } else if path == Path::new("/generated/extra.inc") {
                        b"const EXTRA: usize = 1;".to_vec()
                    } else {
                        generated.as_bytes().to_vec()
                    })
                })
                .is_err(),
                "{generated}"
            );
            assert!(
                out_dir_is_include_only(deps, |path| {
                    Ok(if path == Path::new("src.rs") {
                        valid.as_bytes().to_vec()
                    } else if path == Path::new("/generated/blob.bin") {
                        vec![0xff, 0x00, 0xfe]
                    } else if path == Path::new("/generated/extra.inc") {
                        generated.as_bytes().to_vec()
                    } else {
                        b"fn generated() {}".to_vec()
                    })
                })
                .is_err(),
                "non-rs prerequisite: {generated}"
            );
        }
        assert!(
            out_dir_is_include_only(deps, |path| {
                Ok(if path == Path::new("src.rs") {
                    valid.as_bytes().to_vec()
                } else if path == Path::new("/generated/blob.bin") {
                    vec![0xff, 0x00, 0xfe]
                } else {
                    b"fn generated() {}".to_vec()
                })
            })
            .unwrap()
        );
        assert!(
            !out_dir_is_include_only(deps, |_| {
                Ok(format!("// {valid}\nproc_macro_generated_env!();").into_bytes())
            })
            .unwrap()
        );
    }

    #[test]
    fn literal_trailing_backslash_does_not_merge_prerequisites_or_hide_the_make_rule() {
        let input = b"lib.d: lib.rs first\\ second\n\nlib.rs:\nfirst\\:\nsecond:\n";
        let output = rewrite(input, |path| path.to_vec()).unwrap();
        assert_eq!(
            output,
            b"# lib.d: lib.rs second first\\\n\nlib.d: lib.rs second first\\\\\n\nlib.rs:\nfirst\\\\:\nsecond:\n"
        );
    }

    #[test]
    fn rewritten_paths_keep_cargo_and_make_escaping() {
        let contents = b"/sandbox/out/a.d: lib.rs /sandbox/out/file\\ name\n\n/sandbox/out/file\\ name:\n# env-dep:OUT_DIR=/sandbox/out\n";
        let local = br#"/local "name"\folder#$"#;
        let rewritten = rewrite(contents, |path| {
            path.strip_prefix(b"/sandbox/out").map_or_else(
                || path.to_vec(),
                |suffix| [local.as_slice(), suffix].concat(),
            )
        })
        .unwrap();
        let mut lines = rewritten.split(|byte| *byte == b'\n');
        let cargo = lines.next().unwrap();
        let (_, deps) =
            cargo.split_at(cargo.windows(2).position(|value| value == b": ").unwrap() + 2);
        assert_eq!(
            paths(deps),
            [
                b"lib.rs".to_vec(),
                [local.as_slice(), b"/file name"].concat()
            ]
        );
        let make = lines.next().unwrap();
        assert!(make.ends_with(br#"lib.rs /local\ "name"\folder\#$$/file\ name"#));
        let env = rewritten
            .split(|byte| *byte == b'\n')
            .find(|line| line.starts_with(ENV))
            .unwrap();
        assert_eq!(
            environment(env).unwrap().unwrap().value.as_deref(),
            Some(local.as_slice())
        );
    }
}
