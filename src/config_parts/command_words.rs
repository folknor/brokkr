//! Finds a `cargo` or `rustc` command in a shell command line, for the
//! `[[script_check]]` load-time rule, and `cargo` in the argv of a `brokkr
//! lock run`.
//!
//! This is a diagnostic, not the enforcement, and a false hit is a config
//! that won't load. So it answers only where the command position is certain:
//! the first word of a simple command, past reserved words, assignments and
//! redirections, and past the prefix commands in [`PREFIXES`] with options
//! it knows. A simple command with an option it doesn't know is passed over.
//! Text it can't place is left alone as a whole: a `case`, a function, a
//! here-document, an unclosed quote. A name the shell only reads, such as a
//! `grep` pattern or a file name, never counts. A missed command is no reason
//! to teach this file more grammar.

/// A `cargo` or `rustc` the command line runs.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CompilerCommand {
    pub(super) tool: &'static str,
    /// cargo's subcommand, when it is written out.
    pub(super) subcommand: Option<String>,
}

/// Nested `sh -c` strings and substitutions followed this far.
const MAX_NESTING: usize = 8;

/// The words a simple command may follow in the same list.
const OPENERS: &[&str] = &[
    "!", "{", "if", "then", "elif", "else", "while", "until", "do",
];

/// Words that open a construct whose words are not commands.
const UNPLACED: &[&str] = &["case", "[[", "function", "coproc"];

const SHELLS: &[&str] = &["sh", "bash", "dash", "ksh", "zsh"];

/// The options that leave `sh -c` running its string: `-e`, `-u`, `-x`, `-o`
/// with a name, and `-c` itself. `-n` only checks the syntax.
const SHELL_OPTIONS: &str = "ceuxo";

/// The names `-o` may take, so without `noexec`, which is `-n`.
const SHELL_OPTION_NAMES: &[&str] = &["errexit", "nounset", "pipefail", "xtrace"];

/// Where a program with a path has to be to count as the system's own `env`
/// or shell, and not a project's script of the same name.
const SYSTEM_DIRECTORIES: &[&str] = &["/bin", "/usr/bin"];

/// A command that runs the command given as its operands.
struct Prefix {
    name: &'static str,
    /// Options that stand alone.
    flags: &'static [&'static str],
    /// Options that take the next word, or a value after `=` when long.
    values: &'static [&'static str],
    /// Operands before the command, such as `timeout`'s duration.
    operands: usize,
    /// Whether `NAME=VALUE` words may precede the command.
    assignments: bool,
}

const PREFIXES: &[Prefix] = &[
    Prefix {
        name: "env",
        flags: &["-", "-i", "--ignore-environment"],
        values: &["-u", "--unset", "-C", "--chdir"],
        operands: 0,
        assignments: true,
    },
    // Without -v and -V, which only look a name up.
    Prefix {
        name: "command",
        flags: &["-p"],
        values: &[],
        operands: 0,
        assignments: false,
    },
    Prefix {
        name: "exec",
        flags: &["-c", "-l"],
        values: &["-a"],
        operands: 0,
        assignments: false,
    },
    Prefix {
        name: "nohup",
        flags: &[],
        values: &[],
        operands: 0,
        assignments: false,
    },
    Prefix {
        name: "nice",
        flags: &[],
        values: &["-n", "--adjustment"],
        operands: 0,
        assignments: false,
    },
    Prefix {
        name: "time",
        flags: &["-p"],
        values: &[],
        operands: 0,
        assignments: false,
    },
    Prefix {
        name: "timeout",
        flags: &["--foreground", "--preserve-status", "-v", "--verbose"],
        values: &["-k", "--kill-after", "-s", "--signal"],
        operands: 1,
        assignments: false,
    },
];

/// The first `cargo` or `rustc` that `text` certainly runs.
pub(super) fn compiler_command(text: &str) -> Option<CompilerCommand> {
    let mut found = Vec::new();
    scan(text, 0, &mut found);
    found.into_iter().next()
}

/// Whether running `argv` as it is, without a shell around it, names a `cargo`
/// that this file can place, anywhere in it: the program itself, one behind a
/// prefix command, or one in the text of a `sh -c`. For `brokkr lock run`. An
/// operand another program only reads is none, whatever it spells.
pub(crate) fn argv_names_cargo(argv: &[String]) -> bool {
    let mut found = Vec::new();
    run_words(argv, 0, &mut found);
    found.iter().any(|command| command.tool == "cargo")
}

/// Add every compiler command of `text` to `found`, in order.
fn scan(text: &str, nesting: usize, found: &mut Vec<CompilerCommand>) {
    if nesting > MAX_NESTING {
        return;
    }
    let mut lexer = Lexer::new(text);
    lexer.run();
    if lexer.unplaced {
        return;
    }
    for words in &lexer.commands {
        simple_command(words, nesting, found);
    }
    for inner in &lexer.substitutions {
        scan(inner, nesting + 1, found);
    }
}

fn simple_command(words: &[String], nesting: usize, found: &mut Vec<CompilerCommand>) {
    let start = words
        .iter()
        .position(|word| !OPENERS.contains(&word.as_str()) && !is_assignment(word));
    if let Some(start) = start {
        run_words(&words[start..], nesting, found);
    }
}

fn run_words(words: &[String], nesting: usize, found: &mut Vec<CompilerCommand>) {
    if nesting > MAX_NESTING {
        return;
    }
    match placed(words) {
        Some(Placed::Compiler(command)) => found.push(command),
        Some(Placed::Words(words)) => run_words(words, nesting + 1, found),
        Some(Placed::Script(text)) => scan(text, nesting + 1, found),
        None => {}
    }
}

/// What a command runs, as far as its words say.
enum Placed<'a> {
    Compiler(CompilerCommand),
    /// Another command, given as operands.
    Words(&'a [String]),
    /// A shell's `-c` string.
    Script(&'a str),
}

/// The command `words` run: the first is the program's name.
fn placed(words: &[String]) -> Option<Placed<'_>> {
    let (program, args) = words.split_first()?;
    let (directory, name) = match program.rsplit_once('/') {
        Some((directory, name)) => (Some(directory), name),
        None => (None, program.as_str()),
    };
    let system = directory.is_none_or(|directory| SYSTEM_DIRECTORIES.contains(&directory));
    match name {
        "cargo" => Some(Placed::Compiler(CompilerCommand {
            tool: "cargo",
            subcommand: cargo_subcommand(args),
        })),
        "rustc" => Some(Placed::Compiler(CompilerCommand {
            tool: "rustc",
            subcommand: None,
        })),
        _ if !system => None,
        // `rustup run TOOLCHAIN COMMAND`. Its other commands run nothing.
        "rustup" => {
            let args = args.strip_prefix(&["run".to_owned()])?;
            let args = args.strip_prefix(&["--install".to_owned()]).unwrap_or(args);
            let toolchain = args.first()?;
            if toolchain.starts_with('-') {
                return None;
            }
            Some(Placed::Words(&args[1..]))
        }
        _ if SHELLS.contains(&name) => shell_script(args).map(Placed::Script),
        _ => {
            let prefix = PREFIXES.iter().find(|prefix| prefix.name == name)?;
            prefix.command(args).map(Placed::Words)
        }
    }
}

impl Prefix {
    /// The words of the command this one runs, or `None` past an option
    /// that isn't known, since the next word could be its value.
    fn command<'a>(&self, mut args: &'a [String]) -> Option<&'a [String]> {
        while let Some((option, rest)) = args.split_first() {
            if option == "--" {
                args = rest;
                break;
            }
            if !option.starts_with('-') {
                break;
            }
            if self.flags.contains(&option.as_str()) || self.has_value(option) {
                args = rest;
            } else if self.values.contains(&option.as_str()) {
                args = rest.get(1..)?;
            } else {
                return None;
            }
        }
        if self.assignments {
            let start = args.iter().position(|word| !is_assignment(word))?;
            args = &args[start..];
        }
        args.get(self.operands..)
    }

    /// `--unset=NAME`, and `-n5` for a one-letter option.
    fn has_value(&self, option: &str) -> bool {
        self.values.iter().any(|known| {
            option.strip_prefix(known).is_some_and(|value| {
                if known.starts_with("--") {
                    value.starts_with('=')
                } else {
                    !value.is_empty()
                }
            })
        })
    }
}

/// The script of `sh OPTIONS -c SCRIPT`. The words after it are `$0` and up.
fn shell_script(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    let mut command_string = false;
    while let Some(arg) = args.next() {
        let Some(letters) = arg.strip_prefix('-') else {
            return command_string.then_some(arg.as_str());
        };
        if letters.is_empty() || !letters.chars().all(|c| SHELL_OPTIONS.contains(c)) {
            return None;
        }
        command_string |= letters.contains('c');
        // `-o NAME`, also at the end of a cluster such as `-euo`.
        if letters.contains('o') && !SHELL_OPTION_NAMES.contains(&args.next()?.as_str()) {
            return None;
        }
    }
    None
}

/// `cargo +nightly --config X doc` is `doc`.
fn cargo_subcommand(args: &[String]) -> Option<String> {
    const VALUES: &[&str] = &["--color", "--config", "-Z", "-C"];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if VALUES.contains(&arg.as_str()) {
            args.next();
        } else if !arg.starts_with(['-', '+']) {
            return arg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .then(|| arg.clone());
        }
    }
    None
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Splits a command line into the words of its simple commands. An expansion
/// leaves a `$` in its word, so no expanded name can equal a literal one.
struct Lexer<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    commands: Vec<Vec<String>>,
    /// The text inside each `$(...)` and backtick pair.
    substitutions: Vec<String>,
    words: Vec<String>,
    /// `None` between words. A quoted empty word is `Some("")`.
    word: Option<String>,
    /// The next word is a redirection's file.
    target: bool,
    /// Something here can't be placed, so nothing here is answered.
    unplaced: bool,
}

impl<'a> Lexer<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            chars: text.chars().peekable(),
            commands: Vec::new(),
            substitutions: Vec::new(),
            words: Vec::new(),
            word: None,
            target: false,
            unplaced: false,
        }
    }

    fn run(&mut self) {
        while let Some(c) = self.chars.next() {
            match c {
                '\n' | ';' | '&' | '|' | ')' => self.end_command(),
                _ if c.is_whitespace() => self.end_word(),
                // A subshell. After a word it is a function or an array.
                '(' => {
                    self.end_word();
                    if self.words.iter().any(|w| !OPENERS.contains(&w.as_str())) {
                        self.unplaced = true;
                    }
                    self.end_command();
                }
                '<' | '>' => self.redirection(c),
                '#' if self.word.is_none() => while self.chars.next_if(|&c| c != '\n').is_some() {},
                _ => self.word_char(c),
            }
        }
        self.end_command();
    }

    fn word_char(&mut self, c: char) {
        match c {
            '\\' => match self.chars.next() {
                // A continued line.
                Some('\n') => {}
                Some(escaped) => self.push(escaped),
                None => self.unplaced = true,
            },
            '\'' => {
                let text = self.until('\'');
                self.push_str(&text);
            }
            '"' => self.double_quoted(),
            '$' => self.expansion(),
            '`' => self.backticks(),
            _ => self.push(c),
        }
    }

    fn push(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    fn push_str(&mut self, text: &str) {
        self.word.get_or_insert_default().push_str(text);
    }

    /// Text up to `end`, which is consumed.
    fn until(&mut self, end: char) -> String {
        let mut text = String::new();
        loop {
            match self.chars.next() {
                Some(c) if c == end => return text,
                Some(c) => text.push(c),
                None => {
                    self.unplaced = true;
                    return text;
                }
            }
        }
    }

    fn double_quoted(&mut self) {
        self.push_str("");
        loop {
            match self.chars.next() {
                Some('"') => return,
                Some('\\') => match self.chars.next() {
                    Some('\n') => {}
                    Some(c @ ('$' | '`' | '"' | '\\')) => self.push(c),
                    Some(c) => {
                        self.push('\\');
                        self.push(c);
                    }
                    None => self.unplaced = true,
                },
                Some('$') => self.expansion(),
                Some('`') => self.backticks(),
                Some(c) => self.push(c),
                None => {
                    self.unplaced = true;
                    return;
                }
            }
        }
    }

    /// After a `$`. The parameter's own text stays in the word.
    fn expansion(&mut self) {
        self.push('$');
        if self.chars.next_if_eq(&'(').is_some() {
            let inner = self.parenthesized();
            // `$((` is arithmetic.
            if !inner.starts_with('(') {
                self.substitutions.push(inner);
            }
        } else if self.chars.next_if_eq(&'{').is_some() {
            let text = self.until('}');
            // A quote or a nested brace could hide the real end.
            if text.contains(['\'', '"', '{', '`', '(']) {
                self.unplaced = true;
            }
        }
    }

    fn backticks(&mut self) {
        self.push('$');
        let inner = self.until('`');
        // Escapes inside backticks have rules of their own.
        if inner.contains('\\') {
            self.unplaced = true;
        }
        self.substitutions.push(inner);
    }

    /// The text up to the parenthesis that closes a `$(`.
    fn parenthesized(&mut self) -> String {
        let mut text = String::new();
        let mut depth = 1_usize;
        while let Some(c) = self.chars.next() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        // An unbalanced one here would be a case pattern or
                        // a comment's.
                        if text.split_whitespace().any(|w| w == "case")
                            || text.contains(['#', '`'])
                            || text.contains("<<")
                        {
                            self.unplaced = true;
                        }
                        return text;
                    }
                }
                '\'' | '"' => {
                    text.push(c);
                    self.copy_quoted(c, &mut text);
                    continue;
                }
                '\\' => {
                    text.push(c);
                    if let Some(escaped) = self.chars.next() {
                        text.push(escaped);
                    }
                    continue;
                }
                _ => {}
            }
            text.push(c);
        }
        self.unplaced = true;
        text
    }

    /// Copy a quoted string through its closing quote.
    fn copy_quoted(&mut self, quote: char, text: &mut String) {
        while let Some(c) = self.chars.next() {
            text.push(c);
            if c == quote {
                return;
            }
            if quote == '"' && c == '\\' {
                if let Some(escaped) = self.chars.next() {
                    text.push(escaped);
                }
            } else if quote == '"' && c == '$' && self.chars.peek() == Some(&'(') {
                // Its own quotes would end this string early.
                self.unplaced = true;
            }
        }
        self.unplaced = true;
    }

    fn redirection(&mut self, first: char) {
        // A number against the operator is a descriptor, not a word.
        if self
            .word
            .as_ref()
            .is_some_and(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()))
        {
            self.word = None;
        }
        self.end_word();
        let mut operator = String::from(first);
        while let Some(c) = self
            .chars
            .next_if(|&c| matches!(c, '<' | '>' | '&') || (c == '|' && first == '>'))
        {
            operator.push(c);
        }
        // A here-document's text, or a process substitution.
        if operator == "<<" || self.chars.peek() == Some(&'(') {
            self.unplaced = true;
        }
        self.target = true;
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else {
            return;
        };
        if std::mem::take(&mut self.target) {
            return;
        }
        let placed = self
            .words
            .iter()
            .any(|w| !OPENERS.contains(&w.as_str()) && !is_assignment(w));
        if !placed && UNPLACED.contains(&word.as_str()) {
            self.unplaced = true;
        }
        self.words.push(word);
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.words.is_empty() {
            self.commands.push(std::mem::take(&mut self.words));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Option<String> {
        compiler_command(text).map(|command| match command.subcommand {
            Some(subcommand) => format!("{} {subcommand}", command.tool),
            None => command.tool.to_owned(),
        })
    }

    #[test]
    fn commands_are_found_where_the_shell_runs_them() {
        for (text, expected) in [
            ("cargo miri test 2>&1 && echo ok", "cargo miri"),
            ("rustc --version", "rustc"),
            ("/usr/bin/cargo tree", "cargo tree"),
            ("\"$HOME/.cargo/bin/cargo\" doc", "cargo doc"),
            ("\\cargo doc", "cargo doc"),
            ("'cargo' doc", "cargo doc"),
            ("cargo +nightly -q --config a=1 doc", "cargo doc"),
            ("cargo --version", "cargo"),
            ("RUSTFLAGS=-Dwarnings cargo build", "cargo build"),
            ("env -i -u X --chdir=/ A=1 cargo build", "cargo build"),
            ("cd crates/a && cargo build", "cargo build"),
            ("cd a;cargo build", "cargo build"),
            ("true\ncargo build", "cargo build"),
            ("echo a \\\n  && cargo build", "cargo build"),
            ("echo x | cargo run", "cargo run"),
            ("(cd a && cargo build)", "cargo build"),
            ("if cargo check; then echo ok; fi", "cargo check"),
            ("! cargo check", "cargo check"),
            (">log 2>&1 cargo check", "cargo check"),
            ("for t in a b; do cargo test -p $t; done", "cargo test"),
            ("out=$(cargo tree) && echo ok", "cargo tree"),
            ("echo \"$(cargo tree)\"", "cargo tree"),
            ("echo `cargo tree`", "cargo tree"),
            ("sh -c 'cargo doc'", "cargo doc"),
            ("bash -euo pipefail -c 'true; cargo doc'", "cargo doc"),
            ("timeout -k 5 60 cargo test", "cargo test"),
            ("nice -n19 cargo test", "cargo test"),
            ("exec cargo test", "cargo test"),
            ("command cargo test", "cargo test"),
            ("rustup run nightly cargo fmt", "cargo fmt"),
            ("/usr/bin/env cargo test", "cargo test"),
        ] {
            assert_eq!(found(text).as_deref(), Some(expected), "{text}");
        }
    }

    #[test]
    fn cargo_is_found_anywhere_in_an_argv_and_never_in_what_a_program_reads() {
        let argv =
            |words: &[&str]| -> Vec<String> { words.iter().map(|&word| word.to_owned()).collect() };
        for words in [
            &["cargo", "test"][..],
            &["cargo", "metadata"],
            &["/opt/rust/bin/cargo", "+nightly", "miri", "test"],
            &["env", "A=1", "timeout", "60", "cargo", "build"],
            &["sh", "-c", "rustc --version; cd copy && cargo test"],
            &["bash", "-ec", "for t in a b; do cargo run -- $t; done"],
            &["env", "sh", "-c", "x=$(cargo tree)"],
        ] {
            assert!(argv_names_cargo(&argv(words)), "{words:?}");
        }
        for words in [
            &["./swap-toolchain.sh", "nightly"][..],
            &["python3", "scripts/check.py", "cargo"],
            // One argument, which no shell reads.
            &["printf", "%s\n", "x; cargo test"],
            &["echo", "x;", "cargo", "test"],
            &["rustc", "--version"],
            &["sh", "build.sh"],
            &[],
        ] {
            assert!(!argv_names_cargo(&argv(words)), "{words:?}");
        }
    }

    /// Each of these is a config that has to keep loading.
    #[test]
    fn names_the_shell_only_reads_are_left_alone() {
        for text in [
            "grep -rn cargo docs && echo ok",
            "! grep -q 'cargo build' README.md",
            "grep -c rustc < cargo",
            "bash .pre-commit-hooks/check_cargo_conventions.sh",
            "python3 scripts/cargo.py",
            "./scripts/cargo-lint.sh",
            "cargo-deny check",
            "rustdoc --version",
            "ls ~/.cargo/registry",
            "echo done # cargo build",
            "echo 'x; cargo build'",
            "echo \"x && cargo build\"",
            "for t in cargo rustc; do echo $t; done",
            "command -v cargo",
            "command -V rustc",
            "env -u cargo printenv",
            "env cargo=1 printenv",
            "timeout 10 grep cargo README.md",
            "timeout --unknown cargo true",
            "sh -c 'printf \"%s\\n\" \"$0\"' cargo",
            "sh check.sh -c cargo",
            "rustup which cargo",
            "rustup show",
            "cat <<EOF\ncargo build\nEOF",
            "cat <<-'EOF'\n\tcargo build\n\tEOF\necho ok",
            "cat <<EOF\nexample \\\nEOF\ncargo build\nEOF",
            "bash -n -c 'cargo build'",
            "bash -o noexec -c 'cargo build'",
            "bash -o $mode -c 'cargo build'",
            "./scripts/time cargo",
            "./tools/command rustc",
            "case $x in\ncargo) echo ok;;\nesac",
            "cargo() { echo stub; }; cargo build",
            "echo ok > cargo",
            "echo $((1 + 2))",
            "$cargo build",
            "x='unclosed; cargo build",
            "",
        ] {
            assert_eq!(found(text), None, "{text}");
        }
    }
}
