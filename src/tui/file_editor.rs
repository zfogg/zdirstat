use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::Path,
    process::{Command, ExitStatus},
};

/// EDITOR accepts an executable and platform-specific quoted arguments. Only
/// tokenization takes place here. The editor runs directly with inherited I/O.
pub(super) fn launch(path: &Path, configured: Option<OsString>) -> io::Result<ExitStatus> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the editor requires an absolute file path",
        ));
    }
    for editor in candidates(configured)? {
        #[cfg(windows)]
        if Path::new(&editor.program)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "EDITOR must name an executable, not a Windows batch script",
            ));
        }
        match Command::new(&editor.program)
            .args(editor.arguments)
            .arg(path)
            .status()
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not run editor {:?}: {error}", editor.program),
                ));
            }
            Ok(status) => return Ok(status),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "could not find EDITOR, nvim, or vim",
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct EditorCommand {
    program: OsString,
    arguments: Vec<OsString>,
}

fn candidates(setting: Option<OsString>) -> io::Result<Vec<EditorCommand>> {
    let configured = setting
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(parse_setting)
        .transpose()?
        .flatten();
    Ok(configured
        .into_iter()
        .chain(["nvim", "vim"].map(|program| EditorCommand {
            program: program.into(),
            arguments: Vec::new(),
        }))
        .collect())
}

fn parse_setting(value: &OsStr) -> io::Result<Option<EditorCommand>> {
    // An executable can itself have whitespace or a non-Unicode spelling.
    if Path::new(value).components().count() > 1 && Path::new(value).is_file() {
        return Ok(Some(EditorCommand {
            program: std::path::absolute(value)?.into_os_string(),
            arguments: Vec::new(),
        }));
    }
    let words = split_setting(value)?;
    let mut words = words.into_iter();
    Ok(words.next().map(|program| EditorCommand {
        program,
        arguments: words.collect(),
    }))
}

fn split_setting(value: &OsStr) -> io::Result<Vec<OsString>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        shlex::bytes::split(value.as_bytes())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid quoting in EDITOR"))
            .map(|words| words.into_iter().map(OsString::from_vec).collect())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};

        let command: Vec<u16> = value
            .encode_wide()
            .skip_while(|unit| matches!(*unit, 9 | 32))
            .chain([0])
            .collect();
        if command.len() == 1 {
            return Ok(Vec::new());
        }
        let mut count = 0;
        // Shell32 returns one LocalAlloc block containing every UTF-16 argument.
        let args = unsafe { CommandLineToArgvW(command.as_ptr(), &mut count) };
        if args.is_null() {
            return Err(io::Error::last_os_error());
        }
        let words = unsafe {
            let words = std::slice::from_raw_parts(args, count as usize)
                .iter()
                .map(|word| {
                    let length = (0..).take_while(|index| *word.add(*index) != 0).count();
                    OsString::from_wide(std::slice::from_raw_parts(*word, length))
                })
                .collect();
            LocalFree(args.cast());
            words
        };
        Ok(words)
    }
}

pub(super) fn configured_editor() -> Option<OsString> {
    env::var_os("EDITOR")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_arguments_remain_literal_and_precede_fallbacks() {
        let editors = candidates(Some(
            r#"editor -u "my config" "$literal" "two;words""#.into(),
        ))
        .unwrap();
        assert_eq!(editors[0].program, "editor");
        assert_eq!(
            editors[0].arguments,
            ["-u", "my config", "$literal", "two;words"].map(OsString::from)
        );
        assert_eq!(editors[1].program, "nvim");
        assert_eq!(editors[2].program, "vim");
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_and_quoted_arguments_keep_backslashes() {
        let command = parse_setting(OsStr::new(r#"C:\tools\editor.exe -u "C:\my stuff\config""#))
            .unwrap()
            .unwrap();
        assert_eq!(command.program, r"C:\tools\editor.exe");
        assert_eq!(
            command.arguments,
            [OsString::from("-u"), OsString::from(r"C:\my stuff\config")]
        );
    }
}
