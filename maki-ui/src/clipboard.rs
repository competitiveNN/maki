use crate::terminal::{self, ClipboardRoute};
use arboard::Clipboard;
#[cfg(target_os = "linux")]
use arboard::{GetExtLinux, LinuxClipboardKind, SetExtLinux};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub(crate) enum CopyResult {
    Copied,
    Noop,
}

/// Reads the PRIMARY selection, the one middle-click pastes. Only Linux has
/// one, and on Wayland only when the compositor offers it. Blocks until the
/// app owning the selection answers, so never call it on the UI thread.
#[cfg(target_os = "linux")]
pub(crate) fn read_primary_selection() -> Option<String> {
    let mut clipboard = Clipboard::new().ok()?;
    let text = clipboard
        .get()
        .clipboard(LinuxClipboardKind::Primary)
        .text()
        .ok()?;
    (!text.is_empty()).then_some(text)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn read_primary_selection() -> Option<String> {
    None
}

/// Blocks, so never call it on the UI thread.
pub(crate) fn read_text() -> Option<String> {
    let text = Clipboard::new().ok()?.get_text().ok()?;
    (!text.is_empty()).then_some(text)
}

pub(crate) struct ClipboardState {
    native: Option<Clipboard>,
    route: ClipboardRoute,
}

impl ClipboardState {
    pub(crate) fn new() -> Self {
        Self {
            native: Clipboard::new().ok(),
            route: terminal::caps().clipboard,
        }
    }

    /// Copies through the terminal alone, so a test never writes to the
    /// desktop's clipboard.
    #[cfg(test)]
    pub(crate) fn terminal_only() -> Self {
        Self {
            native: None,
            route: ClipboardRoute::NativeElseOsc52,
        }
    }

    pub(crate) fn copy_text(&mut self, text: &str) -> Result<CopyResult, String> {
        Self::copy_text_impl(
            text,
            self.route,
            |t| self.copy_native(t),
            copy_host,
            terminal::copy_to_clipboard,
        )
    }

    fn copy_text_impl<F, H, G>(
        text: &str,
        route: ClipboardRoute,
        native: F,
        host: H,
        osc52: G,
    ) -> Result<CopyResult, String>
    where
        F: FnOnce(&str) -> Result<(), String>,
        H: FnOnce(&str) -> Result<(), String>,
        G: FnOnce(&str) -> Result<(), String>,
    {
        if text.is_empty() {
            return Ok(CopyResult::Noop);
        }
        let native_res = native(text);
        if native_res.is_ok() {
            if route == ClipboardRoute::NativeElseOsc52 {
                return Ok(CopyResult::Copied);
            }
            // NativeAndOsc52: native succeeded, also forward osc52.
            let _ = osc52(text);
            return Ok(CopyResult::Copied);
        }
        // Native failed. A container may still reach the host clipboard
        // through host-spawn.
        let host_res = host(text);
        if host_res.is_ok() {
            return Ok(CopyResult::Copied);
        }
        let osc_res = osc52(text);
        if osc_res.is_ok() {
            return Ok(CopyResult::Copied);
        }
        match (native_res, host_res, osc_res) {
            (Err(n), Err(h), Err(o)) => Err(format!("native ({n}); host ({h}); osc52 ({o})")),
            _ => Ok(CopyResult::Copied),
        }
    }

    fn copy_native(&mut self, text: &str) -> Result<(), String> {
        let Some(clipboard) = &mut self.native else {
            return Err("native clipboard unavailable".into());
        };

        #[cfg(target_os = "linux")]
        {
            let primary = clipboard
                .set()
                .clipboard(LinuxClipboardKind::Primary)
                .text(text);
            let system = clipboard
                .set()
                .clipboard(LinuxClipboardKind::Clipboard)
                .text(text);
            match (primary, system) {
                (_, Ok(())) | (Ok(()), _) => Ok(()),
                (Err(p), Err(s)) => Err(format!("primary: {p}; clipboard: {s}")),
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            clipboard.set_text(text).map_err(|e| e.to_string())
        }
    }
}

static IN_CONTAINER: OnceLock<bool> = OnceLock::new();
static HOST_SPAWN_PATH: OnceLock<Option<&'static str>> = OnceLock::new();
static HOST_CLIPBOARD_TOOL: OnceLock<Option<HostClipboard>> = OnceLock::new();

fn in_container() -> bool {
    *IN_CONTAINER.get_or_init(|| {
        std::path::Path::new("/run/.containerenv").exists()
            || std::path::Path::new("/.dockerenv").exists()
            || std::env::var_os("container").is_some()
    })
}

fn host_spawn_path() -> Option<&'static str> {
    *HOST_SPAWN_PATH.get_or_init(|| {
        ["/usr/bin/host-spawn", "/var/home/fra/bin/host-spawn"]
            .into_iter()
            .find(|p| std::path::Path::new(p).is_file())
    })
}

#[derive(Clone, Copy)]
enum HostClipboard {
    WlCopy,
    Xclip,
    Xsel,
}

impl HostClipboard {
    fn command(self) -> &'static str {
        match self {
            Self::WlCopy => "wl-copy",
            Self::Xclip => "xclip",
            Self::Xsel => "xsel",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::WlCopy => &[],
            Self::Xclip => &["-selection", "clipboard", "-in"],
            Self::Xsel => &["--clipboard", "--input"],
        }
    }
}

fn host_clipboard() -> Option<HostClipboard> {
    *HOST_CLIPBOARD_TOOL.get_or_init(|| {
        if !in_container() {
            return None;
        }
        let host_spawn = host_spawn_path()?;
        for tool in [
            HostClipboard::WlCopy,
            HostClipboard::Xclip,
            HostClipboard::Xsel,
        ] {
            let ok = Command::new(host_spawn)
                .args([
                    "sh",
                    "-c",
                    &format!("command -v \"{}\" >/dev/null 2>&1", tool.command()),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                return Some(tool);
            }
        }
        None
    })
}

fn copy_via_host(text: &str, host_spawn: &str, tool: HostClipboard) -> Result<(), String> {
    let mut child = Command::new(host_spawn)
        .arg(tool.command())
        .args(tool.args())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {} via host-spawn: {e}", tool.command()))?;

    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| format!("write to {}: {e}", tool.command()))?;
    }
    drop(child.stdin.take());

    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait for {}: {e}", tool.command()))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            output.status.to_string()
        } else {
            stderr
        };
        Err(format!("{}: {detail}", tool.command()))
    }
}

fn copy_host(text: &str) -> Result<(), String> {
    let Some(tool) = host_clipboard() else {
        return Err(String::new());
    };
    let Some(host_spawn) = host_spawn_path() else {
        return Err("host-spawn not found".into());
    };
    copy_via_host(text, host_spawn, tool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ClipboardRoute::{NativeAndOsc52, NativeElseOsc52};
    use std::cell::Cell;
    use test_case::test_case;

    fn ok() -> Result<(), String> {
        Ok(())
    }

    fn failed() -> Result<(), String> {
        Err("failed".into())
    }

    #[test_case(NativeElseOsc52, ok(),     ok()     => (true, false, false) ; "native_success_skips_osc52_and_host")]
    #[test_case(NativeElseOsc52, failed(), ok()     => (true, true, false)  ; "native_failure_falls_back_to_host")]
    #[test_case(NativeElseOsc52, failed(), failed() => (true, true, true)  ; "native_and_host_failure_falls_back_to_osc52")]
    #[test_case(NativeAndOsc52,  failed(), ok()     => (true, true, false)  ; "host_succeeds_osc52_skipped")]
    #[test_case(NativeAndOsc52,  failed(), failed() => (true, true, true)  ; "all_fail_calls_all_backends")]
    fn copy_backends(
        route: ClipboardRoute,
        native: Result<(), String>,
        host: Result<(), String>,
    ) -> (bool, bool, bool) {
        let osc52_called = Cell::new(false);
        let host_called = Cell::new(false);
        let result = ClipboardState::copy_text_impl(
            "hello",
            route,
            |_| native,
            |_| {
                host_called.set(true);
                host
            },
            |_| {
                osc52_called.set(true);
                ok()
            },
        );
        (
            matches!(result, Ok(CopyResult::Copied)),
            host_called.get(),
            osc52_called.get(),
        )
    }

    #[test_case(NativeElseOsc52 ; "native_else_osc52")]
    #[test_case(NativeAndOsc52  ; "native_and_osc52")]
    fn empty_text_is_noop_and_skips_all_backends(route: ClipboardRoute) {
        let called = Cell::new(false);
        let result = ClipboardState::copy_text_impl(
            "",
            route,
            |_| {
                called.set(true);
                Ok(())
            },
            |_| {
                called.set(true);
                Ok(())
            },
            |_| {
                called.set(true);
                Ok(())
            },
        );
        assert!(matches!(result, Ok(CopyResult::Noop)));
        assert!(!called.get(), "empty text must not reach any backend");
    }

    #[test]
    fn all_failing_composes_errors() {
        let result = ClipboardState::copy_text_impl(
            "hello",
            NativeElseOsc52,
            |_| Err("no display".into()),
            |_| Err("host-spawn failed".into()),
            |_| Err("stdout closed".into()),
        );
        let Err(msg) = result else {
            panic!("expected Err when all backends fail");
        };
        assert_eq!(
            msg,
            "native (no display); host (host-spawn failed); osc52 (stdout closed)"
        );
    }

    #[test]
    fn whitespace_only_text_is_not_noop() {
        let native_called = Cell::new(false);
        let result = ClipboardState::copy_text_impl(
            "   
	",
            NativeElseOsc52,
            |_| {
                native_called.set(true);
                Ok(())
            },
            |_| Ok(()),
            |_| Ok(()),
        );
        assert!(matches!(result, Ok(CopyResult::Copied)));
        assert!(
            native_called.get(),
            "whitespace-only text must still be copied"
        );
    }
}
