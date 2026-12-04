//! Finding the names a file defines: functions, types, modules, headings.
//! Line-based and deliberately simple: it reads declarations, not grammar,
//! so it is fast, needs no parser per language, and can miss unusual layouts.

pub struct Symbol {
    pub name: String,
    pub kind: &'static str,
    pub line: u32,
}

/// The identifier at the start of `s`, if there is one.
fn ident(s: &str) -> Option<&str> {
    let end = s
        .char_indices()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let name = &s[..end];
    match name.chars().next() {
        Some(c) if c.is_alphabetic() || c == '_' => Some(name),
        _ => None,
    }
}

/// Strip any of `prefixes` from the front of `s`, repeatedly.
fn strip_all<'a>(mut s: &'a str, prefixes: &[&str]) -> &'a str {
    loop {
        let before = s;
        for p in prefixes {
            if let Some(rest) = s.strip_prefix(p) {
                s = rest.trim_start();
            }
        }
        if s == before {
            return s;
        }
    }
}

fn keyword(s: &str, table: &[(&str, &'static str)]) -> Option<(String, &'static str)> {
    for (word, kind) in table {
        if let Some(rest) = s.strip_prefix(word) {
            if let Some(name) = ident(rest.trim_start()) {
                return Some((name.to_string(), kind));
            }
        }
    }
    None
}

fn rust(line: &str) -> Option<(String, &'static str)> {
    let mut s = line.trim_start();
    if let Some(rest) = s.strip_prefix("pub(") {
        s = rest.split_once(')').map(|(_, r)| r.trim_start()).unwrap_or(rest);
    }
    s = strip_all(s, &["pub ", "default ", "async ", "unsafe ", "extern \"C\" ", "extern \"system\" "]);
    if let Some(rest) = s.strip_prefix("const ") {
        let rest = rest.trim_start();
        if rest.starts_with("fn ") || rest.starts_with("unsafe ") || rest.starts_with("async ") {
            s = strip_all(rest, &["async ", "unsafe "]);
        }
    }
    if let Some(rest) = s.strip_prefix("impl") {
        if rest.starts_with(' ') || rest.starts_with('<') {
            let name = rest.split('{').next().unwrap_or("").split(" where ").next().unwrap_or("").trim();
            if !name.is_empty() && name.len() <= 100 {
                return Some((name.to_string(), "impl"));
            }
        }
        return None;
    }
    if let Some(rest) = s.strip_prefix("static ") {
        let rest = rest.trim_start().strip_prefix("mut ").unwrap_or(rest.trim_start());
        return ident(rest).map(|n| (n.to_string(), "static"));
    }
    keyword(
        s,
        &[
            ("fn ", "fn"),
            ("struct ", "struct"),
            ("enum ", "enum"),
            ("trait ", "trait"),
            ("mod ", "mod"),
            ("type ", "type"),
            ("const ", "const"),
            ("union ", "union"),
            ("macro_rules! ", "macro"),
        ],
    )
}

fn script(line: &str) -> Option<(String, &'static str)> {
    let s = strip_all(line.trim_start(), &["export ", "default ", "declare ", "async ", "abstract "]);
    if let Some(found) = keyword(
        s,
        &[
            ("function* ", "function"),
            ("function ", "function"),
            ("class ", "class"),
            ("interface ", "interface"),
            ("type ", "type"),
            ("enum ", "enum"),
            ("namespace ", "namespace"),
        ],
    ) {
        return Some(found);
    }
    for decl in ["const ", "let ", "var "] {
        if let Some(rest) = s.strip_prefix(decl) {
            let name = ident(rest)?;
            let value = rest[name.len()..].split_once('=').map(|(_, v)| v.trim_start())?;
            if value.starts_with("function") || value.starts_with("async") || value.contains("=>") {
                return Some((name.to_string(), "function"));
            }
        }
    }
    None
}

fn python(line: &str) -> Option<(String, &'static str)> {
    let s = strip_all(line.trim_start(), &["async "]);
    keyword(s, &[("def ", "function"), ("class ", "class")])
}

fn go(line: &str) -> Option<(String, &'static str)> {
    let s = line.trim_start();
    if let Some(rest) = s.strip_prefix("func ") {
        let rest = rest.trim_start();
        // A method: `func (r *T) Name(`.
        let rest = match rest.strip_prefix('(') {
            Some(inner) => inner.split_once(')').map(|(_, r)| r.trim_start())?,
            None => rest,
        };
        return ident(rest).map(|n| (n.to_string(), "function"));
    }
    keyword(s, &[("type ", "type")])
}

fn gml(line: &str) -> Option<(String, &'static str)> {
    let s = line.trim_start();
    if let Some(found) = keyword(s, &[("function ", "function"), ("#macro ", "macro"), ("enum ", "enum")]) {
        return Some(found);
    }
    // `name = function(` at the start of a line.
    let name = ident(s)?;
    let rest = s[name.len()..].trim_start().strip_prefix('=')?.trim_start();
    rest.starts_with("function").then(|| (name.to_string(), "function"))
}

/// Languages with C-like type declarations: only the types are picked up.
fn c_like(line: &str) -> Option<(String, &'static str)> {
    let mut words = line.split_whitespace();
    for _ in 0..5 {
        let word = words.next()?;
        let kind = match word {
            "class" => "class",
            "struct" => "struct",
            "interface" => "interface",
            "enum" => "enum",
            "namespace" => "namespace",
            "record" => "record",
            "protocol" => "protocol",
            _ => continue,
        };
        let next = words.next()?;
        let next = if next == "class" { words.next()? } else { next };
        return ident(next).map(|n| (n.to_string(), kind));
    }
    None
}

fn heading(line: &str) -> Option<(String, &'static str)> {
    let rest = line.strip_prefix('#')?;
    let text = rest.trim_start_matches('#');
    if !text.starts_with(' ') {
        return None;
    }
    let text = text.trim().trim_end_matches('#').trim();
    (!text.is_empty()).then(|| (text.chars().take(100).collect(), "heading"))
}

/// The names `text` defines, judged by the file's extension.
pub fn extract(path: &str, text: &str) -> Vec<Symbol> {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let reader: fn(&str) -> Option<(String, &'static str)> = match ext.as_str() {
        "rs" => rust,
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => script,
        "py" => python,
        "go" => go,
        "gml" => gml,
        "c" | "h" | "cc" | "cpp" | "hpp" | "cs" | "java" | "kt" | "swift" => c_like,
        "md" | "mdx" => heading,
        _ => return Vec::new(),
    };
    let markdown = matches!(ext.as_str(), "md" | "mdx");
    let mut out = Vec::new();
    let mut in_code_fence = false;
    for (i, line) in text.lines().enumerate() {
        if line.len() > 400 {
            continue; // generated or minified
        }
        if markdown {
            if line.trim_start().starts_with("```") {
                in_code_fence = !in_code_fence;
            }
            if in_code_fence {
                continue;
            }
        }
        if let Some((name, kind)) = reader(line) {
            out.push(Symbol { name, kind, line: i as u32 + 1 });
            if out.len() >= 2000 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(path: &str, text: &str) -> Vec<(String, &'static str)> {
        extract(path, text).into_iter().map(|s| (s.name, s.kind)).collect()
    }

    #[test]
    fn reads_rust_declarations() {
        let text = "pub(crate) async fn load_atlas() {}\npub struct Atlas;\nimpl Drop for Atlas {\n    const fn size() {}\n}\nstatic mut COUNT: u32 = 0;\nlet x = 1;\n";
        assert_eq!(
            names("a.rs", text),
            vec![
                ("load_atlas".into(), "fn"),
                ("Atlas".into(), "struct"),
                ("Drop for Atlas".into(), "impl"),
                ("size".into(), "fn"),
                ("COUNT".into(), "static"),
            ]
        );
    }

    #[test]
    fn reads_scripts_python_go_and_headings() {
        assert_eq!(
            names("a.ts", "export default async function run() {}\nexport const pick = (a) => a;\nconst n = 3;\ninterface Shape {}\n"),
            vec![("run".into(), "function"), ("pick".into(), "function"), ("Shape".into(), "interface")]
        );
        assert_eq!(
            names("a.py", "class Box:\n    async def open(self):\n        pass\n"),
            vec![("Box".into(), "class"), ("open".into(), "function")]
        );
        assert_eq!(
            names("a.go", "func (b *Box) Open() {}\nfunc main() {}\ntype Box struct {}\n"),
            vec![("Open".into(), "function"), ("main".into(), "function"), ("Box".into(), "type")]
        );
        assert_eq!(
            names("a.md", "# Title\n```\n# not a heading\n```\n## Using it\n#hashtag\n"),
            vec![("Title".into(), "heading"), ("Using it".into(), "heading")]
        );
        assert_eq!(names("a.gml", "function draw_hud() {}\n#macro MAX 4\n"), vec![("draw_hud".into(), "function"), ("MAX".into(), "macro")]);
        assert_eq!(names("a.cs", "public sealed class Runner : Base {}\n"), vec![("Runner".into(), "class")]);
        assert!(names("a.txt", "fn nope() {}").is_empty());
    }
}
