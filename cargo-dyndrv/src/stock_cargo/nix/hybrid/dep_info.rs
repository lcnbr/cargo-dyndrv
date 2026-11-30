//! Rustc dep-info has separate escaping rules for paths and environment values.
use color_eyre::eyre::{self, bail};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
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

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) =>
            {
                normalized.pop();
            }
            part => normalized.push(part),
        }
    }
    normalized
}

fn strip_bom_and_shebang(source: &str) -> &str {
    fn is_rust_whitespace(ch: char) -> bool {
        matches!(
            ch,
            '\u{0009}'
                | '\u{000A}'
                | '\u{000B}'
                | '\u{000C}'
                | '\u{000D}'
                | '\u{0020}'
                | '\u{0085}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
        )
    }

    fn skip_trivia(mut rest: &str) -> Option<&str> {
        loop {
            rest = rest.trim_start_matches(is_rust_whitespace);
            if let Some(after_line) = rest.strip_prefix("//") {
                rest = after_line
                    .find('\n')
                    .map_or("", |idx| &after_line[idx + 1..]);
                continue;
            }
            if let Some(mut block) = rest.strip_prefix("/*") {
                let mut depth = 1usize;
                while depth > 0 {
                    let open = block.find("/*");
                    let close = block.find("*/")?;
                    if let Some(open) = open
                        && open < close
                    {
                        depth += 1;
                        block = &block[open + 2..];
                    } else {
                        depth -= 1;
                        block = &block[close + 2..];
                    }
                }
                rest = block;
                continue;
            }
            return Some(rest);
        }
    }

    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    if let Some(after) = source.strip_prefix("#!")
        && !skip_trivia(after).is_some_and(|rest| rest.starts_with('['))
    {
        return source
            .find('\n')
            .map_or("", |newline| &source[newline + 1..]);
    }
    source
}

#[derive(Default)]
struct OutDirScanState {
    found_out_dir_include: bool,
    has_path_attribute: bool,
    opaque_targets: BTreeSet<PathBuf>,
    code_targets: BTreeSet<PathBuf>,
    mod_filenames: BTreeSet<String>,
}

pub(super) fn out_dir_is_include_only(
    contents: &[u8],
    dep_out_dir: &Path,
    resolve: impl Fn(&Path) -> eyre::Result<Vec<u8>>,
) -> eyre::Result<bool> {
    let mut state = OutDirScanState::default();
    let mut unparsed = Vec::new();
    for (index, file) in prerequisites(contents).flat_map(paths).enumerate() {
        let file = Path::new(OsStr::from_bytes(&file));
        let normalized = normalize_path(file);
        if index == 0 {
            state.code_targets.insert(normalized.clone());
        }
        let bytes = resolve(file)?;
        if let Ok(text) = std::str::from_utf8(&bytes)
            && let Ok(tokens) = strip_bom_and_shebang(text).parse::<TokenStream>()
        {
            inspect_out_dir(
                tokens,
                file.parent().unwrap_or(Path::new("")),
                dep_out_dir,
                false,
                &mut state,
            )?;
        } else {
            unparsed.push(normalized);
        }
    }
    for path in unparsed {
        let mod_collision = path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| state.mod_filenames.contains(name));
        if state.has_path_attribute
            || mod_collision
            || !state.opaque_targets.contains(&path)
            || state.code_targets.contains(&path)
        {
            bail!("rustc prerequisite could not be tokenized for OUT_DIR check");
        }
    }
    Ok(state.found_out_dir_include)
}

fn inspect_out_dir(
    tokens: TokenStream,
    file_dir: &Path,
    dep_out_dir: &Path,
    in_attribute: bool,
    state: &mut OutDirScanState,
) -> eyre::Result<()> {
    fn bare_ident(ident: &proc_macro2::Ident) -> String {
        let raw = ident.to_string();
        raw.strip_prefix("r#").unwrap_or(&raw).to_owned()
    }

    fn call(tokens: &[TokenTree], names: &[&str]) -> Option<(String, Delimiter, TokenStream)> {
        let [
            TokenTree::Ident(name),
            TokenTree::Punct(bang),
            TokenTree::Group(args),
        ] = tokens
        else {
            return None;
        };
        let bare = bare_ident(name);
        (names.iter().any(|expected| bare == *expected) && bang.as_char() == '!')
            .then(|| (bare, args.delimiter(), args.stream()))
    }

    fn string(token: &TokenTree) -> Option<String> {
        if let TokenTree::Literal(literal) = token {
            return syn::parse2::<LitStr>(TokenTree::Literal(literal.clone()).into())
                .ok()
                .map(|text| text.value());
        }
        None
    }

    fn strip_trailing_comma(tokens: &[TokenTree]) -> &[TokenTree] {
        match tokens {
            [head @ .., TokenTree::Punct(comma)] if comma.as_char() == ',' => head,
            all => all,
        }
    }

    fn valid_other_env_args(stream: TokenStream) -> bool {
        let args: Vec<_> = stream.into_iter().collect();
        let check_name =
            |token: &TokenTree| string(token).is_some_and(|text| !text.contains("OUT_DIR"));
        match strip_trailing_comma(&args) {
            [first] => check_name(first),
            [first, TokenTree::Punct(comma), message] => {
                comma.as_char() == ',' && check_name(first) && check_name(message)
            }
            _ => false,
        }
    }

    fn parse_out_dir_concat(args: &[TokenTree]) -> Option<String> {
        let (_, Delimiter::Parenthesis, concat) = call(strip_trailing_comma(args), &["concat"])?
        else {
            return None;
        };
        let concat: Vec<_> = concat.into_iter().collect();
        let [env @ .., TokenTree::Punct(comma), suffix] = strip_trailing_comma(&concat) else {
            return None;
        };
        let suffix = string(suffix)?;
        if comma.as_char() != ',' || suffix.contains("OUT_DIR") {
            return None;
        }
        let (_, Delimiter::Parenthesis, env_stream) = call(env, &["env"])? else {
            return None;
        };
        let env_tokens: Vec<_> = env_stream.into_iter().collect();
        matches!(
            strip_trailing_comma(&env_tokens),
            [name] if string(name).as_deref() == Some("OUT_DIR")
        )
        .then_some(suffix)
    }

    let tokens: Vec<_> = tokens.into_iter().collect();
    let mut rest = tokens.as_slice();
    while let [token, tail @ ..] = rest {
        if let Some((macro_name, delimiter, stream)) = rest
            .get(..3)
            .and_then(|slice| call(slice, &["include", "include_str", "include_bytes"]))
        {
            let args: Vec<_> = stream.into_iter().collect();
            if delimiter == Delimiter::Parenthesis
                && let Some(suffix) = parse_out_dir_concat(&args)
            {
                state.found_out_dir_include = true;
                let joined = [dep_out_dir.as_os_str().as_bytes(), suffix.as_bytes()].concat();
                let target = normalize_path(Path::new(OsStr::from_bytes(&joined)));
                if macro_name == "include" {
                    state.code_targets.insert(target);
                } else {
                    state.opaque_targets.insert(target);
                }
                rest = &rest[3..];
                continue;
            }
            if let [single] = strip_trailing_comma(&args)
                && let Some(literal_path) = string(single)
                && !literal_path.contains("OUT_DIR")
            {
                let target = normalize_path(&file_dir.join(literal_path));
                if macro_name == "include" {
                    state.code_targets.insert(target);
                } else {
                    state.opaque_targets.insert(target);
                }
                rest = &rest[3..];
                continue;
            }
            if macro_name == "include" {
                bail!("include! alongside OUT_DIR requires a literal or OUT_DIR concat path");
            }
        }
        if let Some((_, _, env_args)) = rest
            .get(..3)
            .and_then(|slice| call(slice, &["env", "option_env"]))
        {
            if !valid_other_env_args(env_args) {
                bail!("env! or option_env! requires a non-OUT_DIR string literal");
            }
            rest = &rest[3..];
            continue;
        }
        if in_attribute
            && let [TokenTree::Ident(name), TokenTree::Punct(eq), value, ..] = rest
            && bare_ident(name) == "path"
            && eq.as_char() == '='
        {
            state.has_path_attribute = true;
            if let Some(literal_path) = string(value) {
                if literal_path.contains("OUT_DIR") {
                    bail!("OUT_DIR appears inside #[path] attribute");
                }
                state
                    .code_targets
                    .insert(normalize_path(&file_dir.join(literal_path)));
            }
        }
        if !in_attribute
            && let [
                TokenTree::Ident(keyword),
                TokenTree::Ident(module),
                TokenTree::Punct(semi),
                ..,
            ] = rest
            && keyword == "mod"
            && semi.as_char() == ';'
        {
            state
                .mod_filenames
                .insert(format!("{}.rs", bare_ident(module)));
            state.mod_filenames.insert("mod.rs".to_owned());
        }
        let next_attr = matches!(
            rest,
            [TokenTree::Punct(hash), TokenTree::Group(group), ..]
                if hash.as_char() == '#' && group.delimiter() == Delimiter::Bracket
        ) || matches!(
            rest,
            [TokenTree::Punct(hash), TokenTree::Punct(bang), TokenTree::Group(group), ..]
                if hash.as_char() == '#'
                    && bang.as_char() == '!'
                    && group.delimiter() == Delimiter::Bracket
        );
        if next_attr {
            let index = if matches!(rest.get(1), Some(TokenTree::Punct(_))) {
                2
            } else {
                1
            };
            if let Some(TokenTree::Group(group)) = rest.get(index) {
                inspect_out_dir(group.stream(), file_dir, dep_out_dir, true, state)?;
                rest = &rest[index + 1..];
                continue;
            }
        }
        match token {
            TokenTree::Group(group) => {
                inspect_out_dir(group.stream(), file_dir, dep_out_dir, in_attribute, state)?;
            }
            TokenTree::Ident(name) if bare_ident(name) == "OUT_DIR" => {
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
        let deps = b"crate.d: src.rs /generated/source\\ file.rs /generated/extra.inc /generated/blob.bin fixture.rs\n\nsrc.rs:\n/generated/source\\ file.rs:\n/generated/extra.inc:\n/generated/blob.bin:\nfixture.rs:\n# env-dep:OUT_DIR=/generated\n";
        let valid = r#"
            include!(concat!(env!("OUT_DIR"), "/source file.rs"));
            include!(concat!(env!("OUT_DIR"), "/extra.inc"));
            const BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/blob.bin"));
            const FIXTURE: &[u8] = include_bytes!("fixture.rs");
            const V: &str = env!("CARGO_PKG_VERSION");
        "#;
        for generated in [
            r#"const N: usize = env!("OUT_DIR").len();"#,
            r#"const N: usize = env!(concat!("OUT_", "DIR")).len();"#,
            "#!/usr/bin/tool (\nconst N: usize = env\n!(concat!(\"OUT_\", \"DIR\")).len();",
            "#!\u{200e}[doc = env!(concat!(\"OUT_\", \"DIR\"))]\nfn generated() {}",
            "const BAD: &str = \"unterminated;",
            r#"const P: Option<&str> = option_env!(concat!("OUT_", "DIR"));"#,
            r#"const P: Option<&str> = option_env!(r"OUT_DIR");"#,
            r#"const P: &str = env!("OUT_\x44IR");"#,
            r#"other!(env!("OUT_DIR"));"#,
        ] {
            assert!(
                out_dir_is_include_only(deps, Path::new("/generated"), |path| {
                    Ok(if path == Path::new("src.rs") {
                        valid.as_bytes().to_vec()
                    } else if path == Path::new("/generated/blob.bin")
                        || path == Path::new("fixture.rs")
                    {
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
                out_dir_is_include_only(deps, Path::new("/generated"), |path| {
                    Ok(if path == Path::new("src.rs") {
                        valid.as_bytes().to_vec()
                    } else if path == Path::new("/generated/blob.bin")
                        || path == Path::new("fixture.rs")
                    {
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
            out_dir_is_include_only(deps, Path::new("/generated"), |path| {
                Ok(if path == Path::new("src.rs") {
                    valid.as_bytes().to_vec()
                } else if path == Path::new("/generated/blob.bin")
                    || path == Path::new("fixture.rs")
                {
                    vec![0xff, 0x00, 0xfe]
                } else {
                    b"#!/usr/bin/tool (\nfn generated() {}".to_vec()
                })
            })
            .unwrap()
        );
        assert!(
            !out_dir_is_include_only(
                b"crate.d: src.rs\n\nsrc.rs:\n# env-dep:OUT_DIR=/generated\n",
                Path::new("/generated"),
                |_| Ok(format!("/* {valid} */\nproc_macro_generated_env!();").into_bytes()),
            )
            .unwrap()
        );
        assert!(
            out_dir_is_include_only(
                b"crate.d: src/lib.rs src/inner/payload.rs\n\nsrc/lib.rs:\nsrc/inner/payload.rs:\n# env-dep:OUT_DIR=/generated\n",
                Path::new("/generated"),
                |path| {
                    Ok(if path == Path::new("src/lib.rs") {
                        br#"
                            const D: &str = include_str!(concat!(env!("OUT_DIR"), "/ok.txt"));
                            const B: &[u8] = include_bytes!("inner/payload.rs");
                            mod inner { #[path = "payload.rs"] mod payload; }
                        "#
                        .to_vec()
                    } else {
                        b"const BAD: &str = \"unterminated;".to_vec()
                    })
                },
            )
            .is_err()
        );
        assert!(
            out_dir_is_include_only(
                b"crate.d: src/lib.rs src/extra.rs\n\nsrc/lib.rs:\nsrc/extra.rs:\n# env-dep:OUT_DIR=/generated\n",
                Path::new("/generated"),
                |path| {
                    Ok(if path == Path::new("src/lib.rs") {
                        br#"
                            const D: &str = include_str!(concat!(env!("OUT_DIR"), "/ok.txt"));
                            const B: &[u8] = include_bytes!("extra.rs");
                            mod extra;
                        "#
                        .to_vec()
                    } else {
                        b"const BAD: &str = \"unterminated;".to_vec()
                    })
                },
            )
            .is_err()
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
