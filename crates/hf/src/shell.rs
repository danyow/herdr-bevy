//! `hb shell-path` 与 `hb shell install|uninstall|status`：维护 shell 启动文件中的 hb 区块。

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::args::{Arg, Exit, Parser};
use crate::{paths, util, work};

pub const MARK_BEGIN: &str = "# >>> herdr-bevy >>>";
const MARK_END: &str = "# <<< herdr-bevy <<<";
const PATH_BEGIN: &str = "# >>> herdr-bevy path >>>";
const PATH_END: &str = "# <<< herdr-bevy path <<<";

fn zsh() -> bool {
    paths::home().join(".zshrc").exists() || std::env::var("SHELL").unwrap_or_default().ends_with("zsh")
}

pub fn rc_files() -> Vec<PathBuf> {
    let home = paths::home();
    let mut files = vec![home.join(".bashrc")];
    if zsh() {
        files.push(home.join(".zshrc"));
    }
    files
}

fn login_files() -> Vec<PathBuf> {
    let home = paths::home();
    let mut files = vec![home.join(".bashrc")];
    let mut login = [".bash_profile", ".bash_login", ".profile"].iter().map(|n| home.join(n)).find(|p| p.exists());
    if login.is_none() && !zsh() {
        login = Some(home.join(".profile"));
    }
    files.extend(login);
    if zsh() {
        files.push(home.join(".zshenv"));
    }
    files
}

pub fn shell_file() -> PathBuf {
    paths::config_dir().join("shell.sh")
}

/// `hb shell uninstall` 留下的记号：之后应用配置时不再写回 shell 启动文件。
fn disabled_file() -> PathBuf {
    paths::config_dir().join("shell-disabled")
}

pub fn disabled() -> bool {
    disabled_file().exists()
}

fn rc_block() -> String {
    let path = work::shell_quote(&shell_file().to_string_lossy());
    format!("{MARK_BEGIN}\n# hb agent 启动器与会话恢复（hb shell uninstall 可移除）\n[ -f {path} ] && . {path}\n{MARK_END}\n")
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if "\\\"$`".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn path_block(bin_dir: &Path) -> String {
    let home = paths::home();
    let text = match bin_dir.strip_prefix(&home) {
        Ok(rel) => format!("$HOME/{}", escape(&rel.to_string_lossy())),
        Err(_) => escape(&bin_dir.to_string_lossy()),
    };
    format!(
        "{PATH_BEGIN}\n# 让登录和非交互 shell 也能找到 hb（hb config apply 维护）\ncase \":$PATH:\" in\n    *\":{text}:\"*) ;;\n    *) PATH=\"{text}:$PATH\"; export PATH ;;\nesac\n{PATH_END}\n"
    )
}

/// re.sub(r'(\n?)BEGIN.*?END\n?', repl, text, flags=re.S) 的等价实现。
fn replace_blocks(text: &str, begin: &str, end: &str, repl: &str, leading_newline: bool) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(start) = rest.find(begin) else { break };
        let Some(stop) = rest[start + begin.len()..].find(end) else { break };
        let mut head = start;
        if leading_newline && head > 0 && rest.as_bytes()[head - 1] == b'\n' {
            head -= 1;
        }
        let mut tail = start + begin.len() + stop + end.len();
        if rest[tail..].starts_with('\n') {
            tail += 1;
        }
        out.push_str(&rest[..head]);
        out.push_str(repl);
        rest = &rest[tail..];
    }
    out.push_str(rest);
    out
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o644)
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    util::atomic_write(path, text.as_bytes(), mode_of(path)).map_err(|e| util::os_error(&e, Some(path)))
}

/// install_rc 与 install_path 会写的全部文件。
pub fn touched_files() -> Vec<PathBuf> {
    let mut files = rc_files();
    files.extend(login_files().into_iter().filter(|f| !rc_files().contains(f)));
    files
}

pub fn install_rc() -> Result<Vec<String>, String> {
    let mut done = Vec::new();
    for rc in rc_files() {
        let text = fs::read_to_string(&rc).unwrap_or_default();
        let block = rc_block();
        let new = if text.contains(MARK_BEGIN) {
            replace_blocks(&text, MARK_BEGIN, MARK_END, &block, false)
        } else {
            format!("{text}{}{block}", if text.ends_with('\n') || text.is_empty() { "" } else { "\n" })
        };
        if new != text {
            write(&rc, &new)?;
            done.push(rc.to_string_lossy().into_owned());
        }
    }
    Ok(done)
}

pub fn install_path(bin_dir: &Path) -> Result<Vec<String>, String> {
    let mut done = Vec::new();
    let block = path_block(bin_dir);
    for file in login_files() {
        let text = fs::read_to_string(&file).unwrap_or_default();
        let new = if text.contains(PATH_BEGIN) { replace_blocks(&text, PATH_BEGIN, PATH_END, &block, false) } else { format!("{block}{text}") };
        if new != text {
            write(&file, &new)?;
            done.push(file.to_string_lossy().into_owned());
        }
    }
    Ok(done)
}

fn uninstall_rc() -> Result<Vec<String>, String> {
    let mut done = Vec::new();
    for file in login_files() {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        if text.contains(PATH_BEGIN) {
            write(&file, &replace_blocks(&text, PATH_BEGIN, PATH_END, "", false))?;
            done.push(file.to_string_lossy().into_owned());
        }
    }
    for rc in rc_files() {
        let Ok(text) = fs::read_to_string(&rc) else { continue };
        let new = replace_blocks(&text, MARK_BEGIN, MARK_END, "\n", true);
        if new != text {
            write(&rc, &new)?;
            done.push(rc.to_string_lossy().into_owned());
        }
    }
    Ok(done)
}

fn hf_dir() -> PathBuf {
    PathBuf::from(crate::routes::hf_bin()).parent().map(Path::to_path_buf).unwrap_or_default()
}

fn print(lines: Vec<String>) {
    for line in lines.into_iter().filter(|l| !l.is_empty()) {
        println!("{line}");
    }
}

fn finish(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}

pub fn shell_path_main(args: &[OsString]) -> i32 {
    if let Err(Exit::Code(code)) = (Parser { prog: "hb shell-path", description: "", args: vec![] }).parse(args) {
        return code;
    }
    finish(install_path(&hf_dir()).map(print))
}

pub fn shell_main(args: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb shell", description: "", args: vec![Arg::positional("action", "").choices(&["install", "uninstall", "status"])] };
    let matches = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    finish(match matches.value("action").unwrap_or("") {
        "install" => fs::remove_file(disabled_file()).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(util::os_error(&e, None)) }).and_then(|()| install_rc()).and_then(|mut a| {
            a.extend(install_path(&hf_dir())?);
            Ok(a)
        }).map(print),
        "uninstall" => uninstall_rc().and_then(|mut done| {
            util::atomic_write(&disabled_file(), b"", 0o644).map_err(|e| util::os_error(&e, None))?;
            done.push("以后应用配置时不再写回；要恢复时执行 hb shell install".into());
            Ok(done)
        }).map(print),
        _ => {
            let mut seen: Vec<PathBuf> = Vec::new();
            for file in rc_files().into_iter().chain(login_files()) {
                if !seen.contains(&file) {
                    seen.push(file);
                }
            }
            for file in seen {
                let text = fs::read_to_string(&file).unwrap_or_default();
                let marks: Vec<&str> = [("启动器", MARK_BEGIN), ("路径", PATH_BEGIN)].iter().filter(|(_, m)| text.contains(m)).map(|(n, _)| *n).collect();
                println!("{}：{}", file.display(), if marks.is_empty() { "未写入".to_string() } else { marks.join("、") });
            }
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks() {
        let text = "a\n# >>> herdr-bevy >>>\nold\n# <<< herdr-bevy <<<\nb\n";
        assert_eq!(replace_blocks(text, MARK_BEGIN, MARK_END, "NEW\n", false), "a\nNEW\nb\n");
        assert_eq!(replace_blocks(text, MARK_BEGIN, MARK_END, "\n", true), "a\nb\n");
        assert_eq!(escape("a$b\"c"), "a\\$b\\\"c");
    }
}
