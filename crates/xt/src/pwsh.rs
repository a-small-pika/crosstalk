//! Reads a PowerShell script well enough to find .NET file calls that miss.
//!
//! `Set-Location` moves PowerShell and the programs it starts, not .NET:
//! `[IO.File]::ReadAllText('a.md')` still reads from the folder the process
//! started in. A script that moves into a wire and then hands .NET a relative
//! path works on the same file of another checkout, without an error.
//!
//! Not a PowerShell parser. What it cannot tell (a path made by a command, a
//! function's parameter, a folder in an unknown variable) it leaves out, so
//! that what it does report is right.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A .NET file call given a relative path while PowerShell is in another
/// folder than .NET.
#[derive(Debug, Clone, PartialEq)]
pub struct Astray {
    /// The method, as `ReadAllText`.
    pub call: String,
    /// The path as the script gives it.
    pub path: String,
    /// The folder .NET reads it from.
    pub net: PathBuf,
    /// The folder the script has moved to.
    pub here: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// Bare text: `cd`, `-Path`, `$file`, `[IO.File]::ReadAllText`.
    Word(String),
    /// Quoted text, and whether PowerShell fills in the variables in it.
    Text(String, bool),
    /// One of `( ) { } , = | &`, or `;` for the end of a line or statement.
    Mark(char),
}

/// The end of a double-quoted text that starts after `at`, and what is in it.
fn double_quoted(c: &[char], mut at: usize) -> (String, usize) {
    let mut text = String::new();
    while at < c.len() {
        match c[at] {
            '"' if c.get(at + 1) == Some(&'"') => {
                text.push('"');
                at += 2;
            }
            '"' => return (text, at + 1),
            '`' if at + 1 < c.len() => {
                text.push(c[at + 1]);
                at += 2;
            }
            // `$( ... )` holds a script of its own, with its own quotes.
            '$' if c.get(at + 1) == Some(&'(') => {
                let end = sub_expression(c, at + 2);
                text.extend(&c[at..end]);
                at = end;
            }
            other => {
                text.push(other);
                at += 1;
            }
        }
    }
    (text, at)
}

/// Just past the `)` that closes a `$(` whose inside starts at `at`.
fn sub_expression(c: &[char], mut at: usize) -> usize {
    let mut depth = 1;
    while at < c.len() {
        match c[at] {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
            }
            '"' => {
                at = double_quoted(c, at + 1).1;
                continue;
            }
            '\'' => {
                at = (at + 1..c.len()).find(|&i| c[i] == '\'').unwrap_or(c.len());
            }
            _ => {}
        }
        at += 1;
    }
    c.len()
}

fn tokens(script: &str) -> Vec<Tok> {
    let c: Vec<char> = script.chars().collect();
    let (mut out, mut word, mut i) = (Vec::new(), String::new(), 0);
    let flush = |word: &mut String, out: &mut Vec<Tok>| {
        if !word.is_empty() {
            out.push(Tok::Word(std::mem::take(word)));
        }
    };
    while i < c.len() {
        let next = c.get(i + 1).copied();
        match c[i] {
            '`' => {
                // At the end of a line it carries the statement on.
                match next {
                    Some('\r') if c.get(i + 2) == Some(&'\n') => i += 1,
                    Some('\n') | None => {}
                    Some(other) => word.push(other),
                }
                i += 2;
            }
            '#' if word.is_empty() => i = (i..c.len()).find(|&j| c[j] == '\n').unwrap_or(c.len()),
            '<' if word.is_empty() && next == Some('#') => {
                i = (i + 2..c.len()).find(|&j| c[j] == '#' && c.get(j + 1) == Some(&'>')).map_or(c.len(), |j| j + 2);
            }
            '@' if matches!(next, Some('\'' | '"')) => {
                // A here-string: up to a line that starts with the quote and `@`.
                flush(&mut word, &mut out);
                let quote = c[i + 1];
                let start = (i + 2..c.len()).find(|&j| c[j] == '\n').map_or(c.len(), |j| j + 1);
                let end = (start..c.len())
                    .find(|&j| c[j] == quote && c.get(j + 1) == Some(&'@') && c[j - 1] == '\n')
                    .unwrap_or(c.len());
                out.push(Tok::Text(c[start..end].iter().collect(), quote == '"'));
                i = end + 2;
            }
            '\'' => {
                flush(&mut word, &mut out);
                let mut text = String::new();
                i += 1;
                while i < c.len() {
                    if c[i] == '\'' {
                        if c.get(i + 1) != Some(&'\'') {
                            break;
                        }
                        i += 1;
                    }
                    text.push(c[i]);
                    i += 1;
                }
                out.push(Tok::Text(text, false));
                i += 1;
            }
            '"' => {
                flush(&mut word, &mut out);
                let (text, end) = double_quoted(&c, i + 1);
                out.push(Tok::Text(text, true));
                i = end;
            }
            '\n' | ';' => {
                flush(&mut word, &mut out);
                out.push(Tok::Mark(';'));
                i += 1;
            }
            mark @ ('(' | ')' | '{' | '}' | ',' | '=' | '|' | '&') => {
                flush(&mut word, &mut out);
                out.push(Tok::Mark(mark));
                i += 1;
            }
            space if space.is_whitespace() => {
                flush(&mut word, &mut out);
                i += 1;
            }
            other => {
                word.push(other);
                i += 1;
            }
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Whether .NET would read the path from its own folder.
fn is_relative(path: &str) -> bool {
    !path.is_empty() && !path.starts_with(['/', '\\', '~', '$']) && !path.contains([':', '\n'])
}

/// The name of the variable a word is, in lower case: `$File` and
/// `[string]$File` are `file`. `$File.Name` is not one.
fn variable(word: &str) -> Option<String> {
    let name = match word.rsplit_once(']') {
        Some((kind, name)) if kind.starts_with('[') => name,
        _ => word,
    };
    let name = name.strip_prefix('$')?;
    (!name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')).then(|| name.to_lowercase())
}

/// The class and method of `[IO.File]::ReadAllText`, both in lower case and
/// the class without `System.`, and the method as written.
fn static_member(word: &str) -> Option<(String, String, String)> {
    let (left, member) = word.rsplit_once("]::")?;
    let class = left.rsplit('[').next()?.to_lowercase();
    let class = class.strip_prefix("system.").unwrap_or(&class).to_string();
    Some((class, member.to_lowercase(), member.to_string()))
}

/// Classes whose constructor or methods take a path first.
fn takes_a_path(class: &str, member: &str) -> bool {
    match class {
        "io.file" | "io.directory" | "io.compression.zipfile" => true,
        "io.path" => member == "getfullpath",
        "io.fileinfo" | "io.directoryinfo" | "io.filestream" | "io.streamreader" | "io.streamwriter" => member == "new",
        _ => false,
    }
}

struct Reader {
    toks: Vec<Tok>,
    /// Variables whose texts are known: more than one for a list, or for the
    /// variable of a `foreach` over one.
    vars: HashMap<String, Vec<String>>,
    /// Where `Set-Location` has moved to; `None` once that is not known.
    here: Option<PathBuf>,
    net: PathBuf,
    pushed: Vec<Option<PathBuf>>,
    found: Vec<Astray>,
}

impl Reader {
    fn mark(&self, at: usize, mark: char) -> bool {
        self.toks.get(at) == Some(&Tok::Mark(mark))
    }

    /// Whether a statement or an argument is over at `at`.
    fn ends(&self, at: usize) -> bool {
        match self.toks.get(at) {
            None => true,
            Some(Tok::Mark(m)) => matches!(m, ';' | ')' | '}' | '|' | '&'),
            _ => false,
        }
    }

    /// A text with the variables that are known filled in. `None` when it
    /// starts with one that is not: nothing can be said of such a path.
    fn filled(&self, text: &str) -> Option<String> {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            out.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            let len = after.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(after.len());
            let name = after[..len].to_lowercase();
            let known = match (name.as_str(), self.vars.get(&name).map(Vec::as_slice)) {
                // `$env:TEMP` is not the variable `$env`.
                _ if after[len..].starts_with(':') => None,
                ("pwd", _) => self.here.as_ref().map(|h| h.to_string_lossy().into_owned()),
                (_, Some([one])) => Some(one.clone()),
                _ => None,
            };
            match known {
                Some(value) => out.push_str(&value),
                None => out.push_str(&rest[at..at + 1 + len]),
            }
            rest = &after[len..];
        }
        out.push_str(rest);
        (!out.starts_with('$')).then_some(out)
    }

    /// The texts one token stands for.
    fn values(&self, at: usize) -> Option<Vec<String>> {
        match self.toks.get(at)? {
            Tok::Text(text, false) => Some(vec![text.clone()]),
            Tok::Text(text, true) => Some(vec![self.filled(text)?]),
            Tok::Word(word) => match variable(word)?.as_str() {
                "pwd" => Some(vec![self.here.as_ref()?.to_string_lossy().into_owned()]),
                name => self.vars.get(name).cloned(),
            },
            Tok::Mark(_) => None,
        }
    }

    /// The texts of `'a'`, `'a', 'b'` or `@('a', 'b')` from `at` to the end
    /// of the statement or the bracket around it.
    fn list(&self, mut at: usize) -> Option<Vec<String>> {
        let bracket = self.toks.get(at) == Some(&Tok::Word("@".into())) && self.mark(at + 1, '(');
        if bracket {
            at += 2;
        }
        let mut out = Vec::new();
        loop {
            while bracket && self.mark(at, ';') {
                at += 1;
            }
            out.extend(self.values(at)?);
            at += 1;
            if self.mark(at, ',') || (bracket && self.mark(at, ';')) {
                at += 1;
            } else {
                break;
            }
            if bracket && self.mark(at, ')') {
                break;
            }
        }
        if bracket && !self.mark(at, ')') {
            return None;
        }
        self.ends(if bracket { at + 1 } else { at }).then_some(out)
    }

    /// The folder a new value for .NET's own gives, from `at`: a text, or
    /// PowerShell's folder as `$PWD`, `$PWD.Path` or `(Get-Location).Path`.
    fn folder(&self, at: usize) -> Option<PathBuf> {
        let at = if self.mark(at, '(') { at + 1 } else { at };
        if let Some(Tok::Word(word)) = self.toks.get(at) {
            let word = word.to_lowercase();
            if word.starts_with("$pwd") || matches!(word.as_str(), "get-location" | "gl" | "pwd") {
                return self.here.clone();
            }
        }
        match self.values(at)?.as_slice() {
            [one] => Some(self.net.join(one)),
            _ => None,
        }
    }

    /// `Set-Location` and its other names, from the token after it.
    fn moves(&mut self, mut at: usize, push: bool) {
        if push {
            self.pushed.push(self.here.clone());
        }
        while matches!(self.toks.get(at), Some(Tok::Word(w)) if matches!(w.to_lowercase().as_str(), "-path" | "-literalpath" | "-passthru")) {
            at += 1;
        }
        if push && self.ends(at) {
            return;
        }
        let to = match self.toks.get(at) {
            Some(Tok::Word(word)) if !word.starts_with(['-', '+', '~']) => self.filled(word),
            Some(Tok::Text(text, false)) => Some(text.clone()),
            Some(Tok::Text(text, true)) => self.filled(text),
            _ => None,
        };
        // Anything left over (`$dir.FullName`, a wildcard, `(Join-Path ...)`)
        // makes the folder unknown.
        let to = to.filter(|t| self.ends(at + 1) && !t.is_empty() && !t.contains(['$', '*', '?', '\n']));
        self.here = match (to, self.here.take()) {
            (Some(to), _) if Path::new(&to).is_absolute() => Some(PathBuf::from(to)),
            (Some(to), Some(from)) if is_relative(&to) => Some(from.join(to)),
            _ => None,
        };
    }

    /// Note the call when the argument that starts at `at` is a relative
    /// path and .NET is in another folder than PowerShell.
    fn check(&mut self, call: &str, at: usize) {
        if !(self.ends(at + 1) || self.mark(at + 1, ',')) {
            return;
        }
        let (Some(here), Some(values)) = (self.here.clone(), self.values(at)) else { return };
        let real = |p: &Path| crate::procs::fold(&std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()));
        if real(&here) == real(&self.net) {
            return;
        }
        for path in values.into_iter().filter(|v| is_relative(v)) {
            self.found.push(Astray { call: call.to_string(), path, net: self.net.clone(), here: here.clone() });
        }
    }

    /// Where the arguments of a call start, given the token after its `(`.
    fn arguments(&self, mut at: usize) -> Vec<usize> {
        let (mut starts, mut depth) = (vec![at], 0);
        while let Some(tok) = self.toks.get(at) {
            match tok {
                Tok::Mark('(' | '{') => depth += 1,
                Tok::Mark(')' | '}') if depth == 0 => break,
                Tok::Mark(')' | '}') => depth -= 1,
                Tok::Mark(',') if depth == 0 => starts.push(at + 1),
                _ => {}
            }
            at += 1;
        }
        starts
    }

    fn read(mut self) -> Vec<Astray> {
        for i in 0..self.toks.len() {
            let Tok::Word(word) = self.toks[i].clone() else { continue };
            let lower = word.to_lowercase();
            let first = i == 0 || matches!(self.toks[i - 1], Tok::Mark(m) if m != ',' && m != '=');
            match lower.as_str() {
                "set-location" | "cd" | "sl" | "chdir" if first => self.moves(i + 1, false),
                "push-location" | "pushd" if first => self.moves(i + 1, true),
                "pop-location" | "popd" if first => {
                    if let Some(back) = self.pushed.pop() {
                        self.here = back;
                    }
                }
                "foreach" if self.mark(i + 1, '(') => {
                    if let Some(Tok::Word(name)) = self.toks.get(i + 2) {
                        if let Some(name) = variable(name) {
                            match self.list(i + 4) {
                                Some(list) => self.vars.insert(name, list),
                                None => self.vars.remove(&name),
                            };
                        }
                    }
                }
                // Parameters hide variables of the same name.
                "function" | "param" if first => {
                    let open = (i + 1..self.toks.len().min(i + 3)).find(|&j| self.mark(j, '('));
                    for at in open.map(|o| self.arguments(o + 1)).unwrap_or_default() {
                        for tok in self.toks[at..].iter().take_while(|t| !matches!(t, Tok::Mark(_))) {
                            if let Tok::Word(w) = tok {
                                variable(w).map(|name| self.vars.remove(&name));
                            }
                        }
                    }
                }
                "new-object" => {
                    let skip = |at: usize, flags: &[&str]| match self.toks.get(at) {
                        Some(Tok::Word(w)) if flags.contains(&w.to_lowercase().as_str()) => at + 1,
                        _ => at,
                    };
                    let at = skip(i + 1, &["-typename"]);
                    let Some(Tok::Word(class)) = self.toks.get(at).cloned() else { continue };
                    let lower = class.to_lowercase();
                    if takes_a_path(lower.strip_prefix("system.").unwrap_or(&lower), "new") && lower.contains("io.") {
                        let at = skip(at + 1, &["-argumentlist", "-args"]);
                        let at = if self.mark(at, '(') { at + 1 } else { at };
                        self.check(&class, at);
                    }
                }
                _ => {}
            }
            if self.mark(i + 1, '=') {
                let name = word.trim_end_matches(['+', '-', '*', '/']);
                if let Some(name) = variable(name) {
                    match self.list(i + 2).filter(|_| !word.ends_with('+')) {
                        Some(list) => self.vars.insert(name, list),
                        None => self.vars.remove(&name),
                    };
                }
            }
            let Some((class, member, call)) = static_member(&word) else { continue };
            let sets = match (class.as_str(), member.as_str()) {
                ("environment", "currentdirectory") => self.mark(i + 1, '='),
                ("io.directory", "setcurrentdirectory") => true,
                _ => false,
            };
            if sets {
                // The script moves .NET itself. Where to, when it can be told.
                match self.folder(i + 2) {
                    Some(net) => self.net = net,
                    None => return self.found,
                }
            } else if takes_a_path(&class, &member) && self.mark(i + 1, '(') {
                let two = matches!(member.as_str(), "copy" | "move" | "replace" | "createfromdirectory" | "extracttodirectory");
                for at in self.arguments(i + 2).into_iter().take(if two { 2 } else { 1 }) {
                    self.check(&call, at);
                }
            }
        }
        self.found
    }
}

/// The .NET file calls in `script` whose relative path is read from another
/// folder than the one the script has moved to. `start` is the folder the
/// shell starts in.
pub fn astray(script: &str, start: &Path) -> Vec<Astray> {
    Reader {
        toks: tokens(script),
        vars: HashMap::new(),
        here: Some(start.to_path_buf()),
        net: start.to_path_buf(),
        pushed: Vec::new(),
        found: Vec::new(),
    }
    .read()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two folders that are absolute on the system the tests run on.
    const MAIN: &str = if cfg!(windows) { "C:/main" } else { "/main" };
    const WIRE: &str = if cfg!(windows) { "X:/w/a" } else { "/w/a" };

    fn paths(script: &str) -> Vec<String> {
        let script = script.replace("WIRE", WIRE).replace("MAIN", MAIN);
        astray(&script, Path::new(MAIN)).into_iter().map(|a| a.path).collect()
    }

    #[test]
    fn a_relative_path_after_a_move_is_found() {
        for script in [
            "Set-Location WIRE; [IO.File]::WriteAllText('a/b.md', $t)",
            "cd WIRE\n[System.IO.File]::ReadAllText(\"a/b.md\")",
            "cd 'WIRE' && $t=[io.file]::readalltext('a/b.md').Trim()",
            "Set-Location -LiteralPath \"WIRE\"; $f='a/b.md'; $t=[IO.File]::ReadAllText($f)",
            "$f = 'a/b.md'\r\ncd WIRE\r\n[IO.File]::ReadAllText( $F )",
            "$w='WIRE'; cd $w; $d='a'; [IO.File]::Exists(\"$d/b.md\")",
            "$w='WIRE'; cd \"$w/sub\"; [IO.File]::Exists('a/b.md')",
            "pushd WIRE; [void][IO.Directory]::CreateDirectory('a/b.md')",
            "cd WIRE; foreach ($f in 'a/b.md') { [IO.File]::ReadAllText($f) }",
            "cd WIRE; $all = @(\n 'a/b.md'\n); foreach ($f in $all) { [IO.File]::ReadAllText($f) }",
            "cd WIRE; $w = New-Object System.IO.StreamWriter('a/b.md', $false)",
            "cd WIRE; $w = New-Object IO.StreamReader -ArgumentList 'a/b.md'",
            "cd WIRE; $w = [IO.StreamWriter]::new('a/b.md')",
            "cd WIRE; [IO.File]::Copy('MAIN/x', 'a/b.md', $true)",
            "cd WIRE; $p = [IO.Path]::GetFullPath('a/b.md')",
            "if ($x) { cd WIRE }; Write-Output \"$(\"a\" + ')')\"; [IO.File]::ReadAllText('a/b.md')",
            "cd WIRE # don't; cd MAIN\n[IO.File]::ReadAllText('a/b.md')",
        ] {
            assert_eq!(paths(script), ["a/b.md"], "{script}");
        }
        assert_eq!(paths("cd WIRE; $a='x.md','y.md'; foreach($f in $a){[IO.File]::ReadAllText($f)}"), ["x.md", "y.md"]);
        assert_eq!(paths("cd WIRE; [IO.File]::ReadAllText(\"docs/$n.md\")"), ["docs/$n.md"], "relative whatever $n is");
        let found = astray(&format!("cd {WIRE}; cd sub; [IO.File]::ReadAllText('b.md')"), Path::new(MAIN));
        assert_eq!(found[0].here, Path::new(WIRE).join("sub"));
        assert_eq!((found[0].net.as_path(), found[0].call.as_str()), (Path::new(MAIN), "ReadAllText"));
    }

    #[test]
    fn what_is_right_or_cannot_be_told_is_left_alone() {
        for script in [
            // The shell has not moved, or has come back.
            "[IO.File]::ReadAllText('a/b.md')",
            "cd MAIN; [IO.File]::ReadAllText('a/b.md')",
            "pushd WIRE; git status; popd; [IO.File]::ReadAllText('a/b.md')",
            // Full paths.
            "cd WIRE; [IO.File]::ReadAllText('WIRE/a/b.md')",
            "cd WIRE; $f=\"$PWD/a/b.md\"; [IO.File]::ReadAllText($f)",
            "cd WIRE; [IO.File]::ReadAllText(\"$pwd\\a\\b.md\")",
            "cd WIRE; [IO.File]::ReadAllText((Resolve-Path 'a/b.md').Path)",
            "cd WIRE; $f=Join-Path (Get-Location) 'a/b.md'; [IO.File]::ReadAllText($f)",
            "cd WIRE; $f='a/b.md'; $f=(Resolve-Path $f).Path; [IO.File]::ReadAllText($f)",
            "cd WIRE; [IO.File]::ReadAllText(\"$env:TEMP/b.md\")",
            // .NET is moved too.
            "cd WIRE; [Environment]::CurrentDirectory = $PWD; [IO.File]::ReadAllText('a/b.md')",
            "cd WIRE; [Environment]::CurrentDirectory=(Get-Location).Path; [IO.File]::ReadAllText('a/b.md')",
            "cd WIRE; [IO.Directory]::SetCurrentDirectory('WIRE'); [IO.File]::ReadAllText('a/b.md')",
            "cd WIRE; [Environment]::CurrentDirectory = Get-Root; [IO.File]::ReadAllText('a/b.md')",
            // Not known: where the script is, or what a parameter holds.
            "cd (Get-Root); [IO.File]::ReadAllText('a/b.md')",
            "cd $root; [IO.File]::ReadAllText('a/b.md')",
            "cd WIRE; $f='a/b.md'; function Rep($f, $t) { [IO.File]::WriteAllText($f, $t) }",
            // Only a mention of it: text, a here-string, a comment.
            "cd WIRE; xt feedback add \"[IO.File]::WriteAllText('a/b.md', $t) went astray\"",
            "cd WIRE; $s=@'\n[IO.File]::ReadAllText('a/b.md')\n'@\nSet-Content x.ps1 $s",
            "cd WIRE; <# [IO.File]::ReadAllText('a/b.md') #> git status",
            // Other uses of the same classes.
            "cd WIRE; [IO.Path]::GetExtension('a/b.md'); [IO.Path]::Combine('a', 'b.md')",
            "cd WIRE; Get-Content a/b.md; Set-Content -Path 'a/b.md' -Value x",
        ] {
            assert_eq!(paths(script), Vec::<String>::new(), "{script}");
        }
    }

    #[test]
    fn unfinished_scripts_are_read_to_their_end() {
        for script in ["cd 'x", "\"$(", "@'", "@\"\nabc", "<#", "`", "$x =", "[IO.File]::ReadAllText(", "foreach (", "cd", "new-object", "\"a $(b \"c"] {
            assert!(paths(script).is_empty(), "{script}");
        }
    }
}
