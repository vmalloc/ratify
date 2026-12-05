use std::{io::IsTerminal, path::Path};

use termcolor::{Color, ColorChoice, ColorSpec, StandardStream, WriteColor};

/// `ColorChoice::Auto` honors `NO_COLOR` and `TERM`, but it does not check
/// whether the stream is a terminal.
fn color_choice(is_terminal: bool) -> ColorChoice {
    if is_terminal {
        ColorChoice::Auto
    } else {
        ColorChoice::Never
    }
}

pub fn stderr() -> StandardStream {
    StandardStream::stderr(color_choice(std::io::stderr().is_terminal()))
}

pub fn stdout() -> StandardStream {
    StandardStream::stdout(color_choice(std::io::stdout().is_terminal()))
}

pub fn write_colored(
    writer: &mut dyn WriteColor,
    color: Color,
    intense: bool,
    msg: &str,
) -> anyhow::Result<()> {
    writer.set_color(ColorSpec::new().set_fg(Some(color)).set_intense(intense))?;
    write!(writer, "{msg}")?;
    writer.reset()?;
    writer.flush()?;
    Ok(())
}

pub fn print_colored(
    writer: &mut dyn WriteColor,
    color: Color,
    intense: bool,
    msg: &str,
) -> anyhow::Result<()> {
    write_colored(writer, color, intense, msg)?;
    writeln!(writer)?;
    Ok(())
}

pub fn warn(msg: &str) -> anyhow::Result<()> {
    print_colored(
        &mut stderr(),
        Color::Yellow,
        false,
        &format!("Warning: {msg}"),
    )
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Whether prompts can work. Prompts read stdin and write to stderr.
pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Fails early when a prompt cannot work, before any file is hashed.
pub fn ensure_interactive(action: &str, hint: &str) -> anyhow::Result<()> {
    if !is_interactive() {
        anyhow::bail!("{action} needs an interactive terminal. {hint}");
    }
    Ok(())
}
