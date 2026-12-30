//! Turn a small subset of Brush syntax into a fully checked pipeline before doing I/O.
#[cfg(target_os = "wasi")]
pub mod guest;

use brush_parser::{
    ParserOptions,
    ast::{
        Assignment, AssignmentName, AssignmentValue, Command, CommandPrefixOrSuffixItem as Item,
        CompoundListItem, IoFileRedirectKind as Mode, IoFileRedirectTarget, IoRedirect, Pipeline,
        SeparatorOperator, SimpleCommand,
    },
    parse_tokens, tokenize_str,
    word::{self, Parameter, ParameterExpr, WordPiece, WordPieceWithSource},
};

pub const LINE_LIMIT: usize = 256;
pub const RESULT: &str = "/data/result.txt";
const INPUT: &str = "/data/input.txt";

#[derive(Debug, Default)]
pub struct Plan {
    pub stages: Vec<Vec<String>>,
    pub input: Option<&'static str>,
    pub save: bool,
}

fn pipeline(item: &CompoundListItem) -> Option<&[Command]> {
    let CompoundListItem(list, SeparatorOperator::Sequence) = item else {
        return None;
    };
    let Pipeline {
        timed: None,
        bang: false,
        seq,
    } = &list.first
    else {
        return None;
    };
    list.additional.is_empty().then_some(seq)
}

// Only the request's own assignment can be expanded. Never consult the environment
// or parse a substituted value as another shell program.
fn expand(text: &str, binding: Option<(&str, &str)>) -> Option<String> {
    fn append(
        pieces: &[WordPieceWithSource],
        binding: Option<(&str, &str)>,
        out: &mut String,
    ) -> Option<()> {
        for piece in pieces {
            match &piece.piece {
                WordPiece::Text(s) | WordPiece::SingleQuotedText(s) => out.push_str(s),
                WordPiece::DoubleQuotedSequence(inner) => append(inner, binding, out)?,
                WordPiece::ParameterExpansion(ParameterExpr::Parameter {
                    parameter: Parameter::Named(name),
                    indirect: false,
                }) => out.push_str(binding.filter(|(key, _)| key == name)?.1),
                _ => return None,
            }
            if out.len() > LINE_LIMIT {
                return None;
            }
        }
        Some(())
    }

    let pieces = word::parse(text, &ParserOptions::default()).ok()?;
    let mut out = String::new();
    append(&pieces, binding, &mut out)?;
    Some(out)
}

fn assignment(item: &CompoundListItem) -> Option<(&str, String)> {
    let [
        Command::Simple(SimpleCommand {
            prefix: Some(prefix),
            word_or_name: None,
            suffix: None,
        }),
    ] = pipeline(item)?
    else {
        return None;
    };
    let [
        Item::AssignmentWord(
            Assignment {
                name: AssignmentName::VariableName(name),
                value: AssignmentValue::Scalar(value),
                append: false,
                ..
            },
            _,
        ),
    ] = prefix.0.as_slice()
    else {
        return None;
    };
    Some((name, expand(&value.value, None)?))
}

fn source(name: &str) -> Option<&'static str> {
    match name {
        "input.txt" => Some(INPUT),
        "result.txt" => Some(RESULT),
        _ => None,
    }
}

pub fn plan(line: &str) -> Option<Plan> {
    // Exclude recursive forms (subshells, substitutions, arrays, etc.) and
    // multiline constructs before invoking the parser on network input.
    if line.len() >= LINE_LIMIT
        || line.contains("<<")
        || !line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _.,-'\"$=;|<>".contains(&b))
    {
        return None;
    }
    let tokens = tokenize_str(line).ok()?;
    // Bound the grammar as well as the bytes. Avoid recursive compound
    // commands even on malformed input. Quote reserved words to echo them.
    if tokens.len() > 16
        || tokens.iter().any(|token| {
            matches!(
                token.to_str(),
                "if" | "case" | "for" | "select" | "while" | "until" | "function" | "coproc"
            )
        })
    {
        return None;
    }
    let program = parse_tokens(&tokens, &ParserOptions::default()).ok()?;
    let [list] = program.complete_commands.as_slice() else {
        return None;
    };
    let (binding, last) = match list.0.as_slice() {
        [cmd] => (None, cmd),
        [set, cmd] => (Some(assignment(set)?), cmd),
        _ => return None,
    };
    let binding = binding
        .as_ref()
        .map(|(name, value)| (*name, value.as_str()));
    let commands = pipeline(last)?;
    if !(1..=3).contains(&commands.len()) {
        return None;
    }

    let mut plan = Plan::default();
    for (i, cmd) in commands.iter().enumerate() {
        let Command::Simple(SimpleCommand {
            prefix: None,
            word_or_name: Some(name),
            suffix,
        }) = cmd
        else {
            return None;
        };
        let mut args = vec![name.value.clone()];
        for item in suffix.iter().flat_map(|s| &s.0) {
            match item {
                Item::Word(w) => args.push(expand(&w.value, binding)?),
                Item::IoRedirect(IoRedirect::File(
                    None,
                    mode,
                    IoFileRedirectTarget::Filename(file),
                )) => match mode {
                    Mode::Read if i == 0 && plan.input.is_none() => {
                        plan.input = Some(source(&file.value)?)
                    }
                    Mode::Write
                        if i + 1 == commands.len() && !plan.save && file.value == "result.txt" =>
                    {
                        plan.save = true
                    }
                    _ => return None,
                },
                _ => return None,
            }
        }
        // File names are handled by the parent. No tool receives a path.
        match args
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["echo", words @ ..]
                if i == 0 && plan.input.is_none() && !words.iter().any(|s| s.starts_with('-')) => {}
            ["cat", file] if i == 0 && plan.input.is_none() => {
                plan.input = Some(source(file)?);
                args.pop();
            }
            ["cat" | "head" | "wc"] | ["wc", "-c" | "-l" | "-w"] => (),
            ["head", "-n", n]
                if n.bytes().all(|b| b.is_ascii_digit())
                    && matches!(n.parse::<u8>(), Ok(1..=99)) => {}
            _ => return None,
        }
        plan.stages.push(args);
    }
    Some(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_words_and_request_local_variable() {
        let cmd = plan(r#"NAME='two words'; echo "hello $NAME" '$NAME'"#).unwrap();
        assert_eq!(cmd.stages[0], ["echo", "hello two words", "$NAME"]);
        assert!(plan("echo $NAME").is_none());
    }

    #[test]
    fn real_stages_and_parent_redirections() {
        let cmd = plan("cat < input.txt | head -n 2 | wc -l > result.txt").unwrap();
        assert_eq!(cmd.input, Some(INPUT));
        assert!(cmd.save);
        assert_eq!(cmd.stages[0], ["cat"]);
        assert_eq!(cmd.stages[1], ["head", "-n", "2"]);
        assert_eq!(cmd.stages[2], ["wc", "-l"]);
        assert_eq!(plan("cat result.txt").unwrap().input, Some(RESULT));
    }

    #[test]
    fn deny_unsupported_syntax_and_options() {
        for line in [
            "",
            "echo 'unclosed",
            "echo $(id)",
            "echo `id`",
            "echo $PORT",
            "echo a\necho b",
            "sh",
            "cat ../input.txt",
            "cat private.txt",
            "cat > input.txt",
            "cat >> result.txt",
            "cat < input.txt | cat < result.txt",
            "cat > result.txt | cat",
            "echo a; echo b",
            "echo a &",
            "echo a || cat",
            "time cat",
            "echo a | cat | cat | wc",
            "echo --help",
            "head -n 999",
            "wc --files0-from",
            "wc -l input.txt",
            "echo a | sh > result.txt",
            "A=--help; echo $A",
            "A=secret; cat $A",
            "cat 2> result.txt",
            "echo a | echo b",
            "if if if if if if",
            "cat << END",
            "echo a b c d e f g h i j k l m n o p",
            "echo a | cat | echo --help",
            "echo a | cat | wc -c > result.txt > result.txt",
        ] {
            assert!(plan(line).is_none(), "{line:?}");
        }
        assert!(plan(&"x".repeat(LINE_LIMIT)).is_none());
    }
}
