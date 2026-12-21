//! `tugport feedback`: the mail app with an email to Tugport's developers, worded as the panel's *Send feedback…*
//! writes it (web/src/util.ts `feedbackMail`; both tests pin the same text). The details are the version, the system,
//! the CPU architecture and the language, never the host name, a panel address, a project or a service.

/// Where feedback goes.
pub const SUPPORT: &str = "support@borodutch.com";

/// The email: (subject, body, `mailto:` link, the address and details as plain text for when no mail app opens).
fn mail(version: &str, build: &str, os: &str, device: &str, language: &str) -> (String, String, String, String) {
    let subject = format!("Tugport feedback (CLI {version})");
    let app = format!("Tugport CLI {version} ({build})");
    let details: String = [("App", app.as_str()), ("System", os), ("Device", device), ("Language", language)]
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}: {v}\n"))
        .collect();
    let body = format!("\n\n--\n{details}");
    let url = format!("mailto:{SUPPORT}?subject={}&body={}", crate::util::urlencode(&subject), crate::util::urlencode(&body.replace('\n', "\r\n")));
    let text = format!("To: {SUPPORT}\nSubject: {subject}\n\n{details}");
    (subject, body, url, text)
}

fn open(cmd: &str, url: &str) -> bool {
    std::process::Command::new(cmd).arg(url).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn run() {
    let out = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd).args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let os = match std::env::consts::OS {
        "macos" => format!("macOS {}", out("sw_vers", &["-productVersion"]).unwrap_or_default()),
        "linux" => std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|r| r.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| v.trim_matches(['"', '\'']).to_string()))
            .unwrap_or_else(|| "Linux".into()),
        os => os.into(),
    };
    // en_US.UTF-8 → en-US
    let language = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().map(|v| v.split(['.', '@']).next().unwrap_or("").replace('_', "-")).filter(|l| !l.is_empty() && l != "C" && l != "POSIX"))
        .unwrap_or_default();
    let (_, _, url, text) = mail(crate::VERSION, crate::COMMIT, os.trim(), std::env::consts::ARCH, &language);
    // Servers usually have no mail app: without a display, xdg-open would at best hand the link to a terminal browser.
    let opened = match std::env::consts::OS {
        "macos" => open("open", &url),
        _ if std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() => open("xdg-open", &url),
        _ => false,
    };
    if opened {
        println!("Opened your mail app with an email to Tugport's developers. Write above the line and send it.");
    } else {
        println!("No mail app opened. Send your feedback to this address, with these details below it:\n\n{text}\n{url}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn same_email_as_the_panel() {
        let (subject, body, url, text) = super::mail("0.1.97", "abc1234", "Ubuntu 24.04.1 LTS", "x86_64", "en-US");
        assert_eq!(subject, "Tugport feedback (CLI 0.1.97)");
        assert_eq!(body, "\n\n--\nApp: Tugport CLI 0.1.97 (abc1234)\nSystem: Ubuntu 24.04.1 LTS\nDevice: x86_64\nLanguage: en-US\n");
        assert_eq!(
            url,
            "mailto:support@borodutch.com?subject=Tugport%20feedback%20%28CLI%200.1.97%29&body=%0D%0A%0D%0A--%0D%0AApp%3A%20Tugport%20CLI%200.1.97%20%28abc1234%29%0D%0ASystem%3A%20Ubuntu%2024.04.1%20LTS%0D%0ADevice%3A%20x86_64%0D%0ALanguage%3A%20en-US%0D%0A"
        );
        assert_eq!(text, "To: support@borodutch.com\nSubject: Tugport feedback (CLI 0.1.97)\n\nApp: Tugport CLI 0.1.97 (abc1234)\nSystem: Ubuntu 24.04.1 LTS\nDevice: x86_64\nLanguage: en-US\n");
        // No language set (LANG=C on many servers): the line is left out.
        assert!(!super::mail("0.1.97", "dev", "Debian GNU/Linux 12 (bookworm)", "aarch64", "").1.contains("Language"));
    }
}
