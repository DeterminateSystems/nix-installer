use std::collections::HashMap;
use std::io::{stdin, stdout, BufRead, Write};

use eyre::{eyre, WrapErr};
use owo_colors::OwoColorize;
use std::process::ExitCode;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PromptChoice {
    Yes,
    No,
    Explain,
}

// Do not try to get clever!
//
// Mac is extremely janky if you `curl $URL | sudo sh` and the TTY may not be set up right.
// The below method was adopted from Rustup at https://github.com/rust-lang/rustup/blob/3331f34c01474bf216c99a1b1706725708833de1/src/cli/term2.rs#L37
pub(crate) async fn prompt(
    question: impl AsRef<str>,
    default: PromptChoice,
    currently_explaining: bool,
) -> eyre::Result<PromptChoice> {
    let stdout = stdout();
    let terminfo = term::terminfo::TermInfo::from_env().unwrap_or_else(|_| {
        tracing::warn!("Couldn't find terminfo, using empty fallback terminfo");
        term::terminfo::TermInfo {
            names: vec![],
            bools: HashMap::new(),
            numbers: HashMap::new(),
            strings: HashMap::new(),
        }
    });
    let mut term = term::terminfo::TerminfoTerminal::new_with_terminfo(stdout, terminfo);
    let with_confirm = format!(
        "\
        {question}\n\
        \n\
        {are_you_sure} ({yes}/{no}{maybe_explain}): \
    ",
        question = question.as_ref(),
        are_you_sure = "Proceed?".bold(),
        no = if default == PromptChoice::No {
            "[N]o"
        } else {
            "[n]o"
        }
        .red(),
        yes = if default == PromptChoice::Yes {
            "[Y]es"
        } else {
            "[y]es"
        }
        .green(),
        maybe_explain = if !currently_explaining {
            format!(
                "/{}",
                if default == PromptChoice::Explain {
                    "[E]xplain"
                } else {
                    "[e]xplain"
                }
            )
        } else {
            "".into()
        },
    );

    term.write_all(with_confirm.as_bytes())?;
    term.flush()?;

    // The time that the user takes to answer is its own span.
    let input = crate::otel::otel_span!("prompt").in_scope(read_line)?;

    let r = match &*input.to_lowercase() {
        "y" | "yes" => PromptChoice::Yes,
        "n" | "no" => PromptChoice::No,
        "e" | "explain" => PromptChoice::Explain,
        "" => default,
        _ => PromptChoice::No,
    };

    Ok(r)
}

pub(crate) fn read_line() -> eyre::Result<String> {
    let stdin = stdin();
    let stdin = stdin.lock();
    let mut lines = stdin.lines();
    let lines = lines.next().transpose()?;
    match lines {
        None => Err(eyre!("no lines found from stdin")),
        Some(v) => Ok(v),
    }
    .context("unable to read from stdin for confirmation")
}

/// Print `message`, and give the result of a run that stops with no error.
///
/// The run returns the result: it does not exit here, because the spans of the run must end first.
pub(crate) fn clean_exit_with_message(message: impl AsRef<str>) -> eyre::Result<ExitCode> {
    eprintln!("{}", message.as_ref());
    Ok(ExitCode::SUCCESS)
}
