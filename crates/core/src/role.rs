//! 进程角色：一条执行事件是「谁」拉起的。
//!
//! 旧判定只看父进程是不是交互 shell，剩下的全算「间接使用」——代理自测、
//! 安全软件扫盘、安装器探测都会把包刷成 active/indirect。阶段 2 把父进程
//! 先归到角色，再决定这条事件算不算使用：
//! - Human：交互 shell / 资源管理器启动，算「人真的用了」；
//! - Service：常驻服务拉起，算使用（但证据标服务）；
//! - Agent：Trae / 豆包 / Codex 等代理，算使用（证据标代理）；
//! - Build：cargo / npm 等构建工具，算使用（证据标构建）；
//! - Scanner / Installer：扫描器与安装器，永不算使用；
//! - Unknown：无法归类，保守保留，但证据里标明「未知」。
//!
//! 名单是启发式，规则和命中理由都写进证据链，允许用户反驳。

use crate::model::basename;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessRole {
    Human,
    Service,
    Agent,
    Build,
    Scanner,
    Installer,
    Unknown,
}

impl ProcessRole {
    /// 按父进程名（可带命令行做 install 子命令判别）归类。
    pub fn of(parent: &str, command_line: Option<&str>) -> Self {
        let p = basename(parent).to_ascii_lowercase();
        let p = p.trim_end_matches(".exe");
        let cmd = command_line.unwrap_or("").to_ascii_lowercase();
        let is_install_cmd = [" install", " uninstall", " add ", " remove "]
            .iter()
            .any(|needle| cmd.contains(needle));

        if matches!(
            p,
            "powershell"
                | "pwsh"
                | "cmd"
                | "bash"
                | "zsh"
                | "fish"
                | "sh"
                | "windowsterminal"
                | "conhost"
                | "explorer"
                | "openconsole"
        ) {
            return Self::Human;
        }
        if matches!(
            p,
            "services"
                | "svchost"
                | "systemd"
                | "launchd"
                | "moviepilot"
                | "nginx"
                | "docker"
                | "dockerd"
                | "containerd"
                | "pm2"
                | "supervisord"
        ) {
            return Self::Service;
        }
        if matches!(
            p,
            "trae"
                | "doubao"
                | "code"
                | "codex"
                | "cursor"
                | "claude"
                | "windsurf"
                | "cline"
                | "aider"
                | "gemini"
                | "qclaw"
                | "openclaw"
                | "openclaw-gateway"
        ) {
            return Self::Agent;
        }
        if matches!(
            p,
            "msmpeng"
                | "mpdefendercoreservice"
                | "searchindexer"
                | "everything"
                | "clamd"
                | "clamscan"
                | "sophos"
                | "huorong"
                | "360tray"
                | "qqpcmgr"
        ) {
            return Self::Scanner;
        }
        if matches!(
            p,
            "msiexec" | "winget" | "choco" | "scoop" | "setup" | "installer" | "unins000"
        ) || (matches!(p, "npm" | "pnpm" | "yarn" | "pip" | "uv") && is_install_cmd)
        {
            return Self::Installer;
        }
        if matches!(
            p,
            "cargo"
                | "rustc"
                | "msbuild"
                | "gradle"
                | "mvn"
                | "javac"
                | "cmake"
                | "ninja"
                | "make"
                | "tsc"
                | "webpack"
                | "vite"
                | "rollup"
                | "esbuild"
                | "npm"
                | "pnpm"
                | "yarn"
        ) {
            return Self::Build;
        }
        Self::Unknown
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Service => "service",
            Self::Agent => "agent",
            Self::Build => "build",
            Self::Scanner => "scanner",
            Self::Installer => "installer",
            Self::Unknown => "unknown",
        }
    }

    /// 证据链里给用户看的中文标签。
    pub fn label_cn(self) -> &'static str {
        match self {
            Self::Human => "人工",
            Self::Service => "服务",
            Self::Agent => "代理",
            Self::Build => "构建",
            Self::Scanner => "扫描器",
            Self::Installer => "安装器",
            Self::Unknown => "未知",
        }
    }

    /// 扫描器与安装器不是「使用」：它们的访问只证明文件存在。
    pub fn is_noise(self) -> bool {
        matches!(self, Self::Scanner | Self::Installer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_parents() {
        assert_eq!(ProcessRole::of("powershell.exe", None), ProcessRole::Human);
        assert_eq!(ProcessRole::of("explorer.exe", None), ProcessRole::Human);
        assert_eq!(ProcessRole::of("Trae.exe", None), ProcessRole::Agent);
        assert_eq!(ProcessRole::of("Doubao.exe", None), ProcessRole::Agent);
        assert_eq!(ProcessRole::of("cargo.exe", None), ProcessRole::Build);
        assert_eq!(ProcessRole::of("MsMpEng.exe", None), ProcessRole::Scanner);
        assert_eq!(ProcessRole::of("services.exe", None), ProcessRole::Service);
        assert_eq!(ProcessRole::of("msiexec.exe", None), ProcessRole::Installer);
        assert_eq!(ProcessRole::of("unknown.exe", None), ProcessRole::Unknown);
    }

    #[test]
    fn npm_install_is_installer_but_npm_run_is_build() {
        assert_eq!(
            ProcessRole::of("npm.exe", Some("npm install -g pkg")),
            ProcessRole::Installer
        );
        assert_eq!(
            ProcessRole::of("npm.exe", Some("npm run build")),
            ProcessRole::Build
        );
    }

    #[test]
    fn scanner_and_installer_are_noise() {
        assert!(ProcessRole::of("MsMpEng.exe", None).is_noise());
        assert!(ProcessRole::of("msiexec.exe", None).is_noise());
        assert!(!ProcessRole::of("powershell.exe", None).is_noise());
        assert!(!ProcessRole::of("Trae.exe", None).is_noise());
    }
}
