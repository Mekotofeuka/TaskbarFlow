use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TASK_NAME: &str = "TaskbarFlow";

#[derive(Debug, Clone, Copy, Default)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub delay_sec: u32,
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn query_status() -> AutostartStatus {
    let Ok(out) = Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME, "/XML"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return AutostartStatus::default();
    };
    if !out.status.success() {
        return AutostartStatus::default();
    }
    let xml = decode_xml_bytes(&out.stdout);
    let delay_sec = parse_xml_delay(&xml).unwrap_or(3);
    AutostartStatus {
        enabled: true,
        delay_sec,
    }
}

fn build_task_xml(exe_path: &Path, delay_sec: u32) -> String {
    let delay = delay_sec.clamp(0, 60);
    let exe_escaped = xml_escape(&exe_path.to_string_lossy());
    let work_dir = exe_path
        .parent()
        .map(|p| xml_escape(&p.to_string_lossy()))
        .unwrap_or_default();

    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>TaskbarFlow native taskbar engine</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <Delay>PT{delay}S</Delay>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe_escaped}"</Command>
      <Arguments>--daemon</Arguments>
      <WorkingDirectory>{work_dir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    )
}

pub fn enable(exe_path: &Path, delay_sec: u32) -> anyhow::Result<()> {
    let xml = build_task_xml(exe_path, delay_sec);

    let tmp_xml = std::env::temp_dir().join(format!("taskbarflow-task-{}.xml", std::process::id()));
    let _cleanup = TempFileGuard(tmp_xml.clone());

    // schtasks /XML expects UTF-16LE with BOM.
    let mut utf16 = Vec::with_capacity(xml.len() * 2 + 2);
    utf16.extend_from_slice(&[0xFF, 0xFE]);
    for u in xml.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&tmp_xml, utf16)?;

    let out = Command::new("schtasks")
        .args(["/Create", "/TN", TASK_NAME, "/XML"])
        .arg(&tmp_xml)
        .arg("/F")
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("schtasks create failed: {stderr}");
    }
    Ok(())
}

pub fn disable() -> anyhow::Result<()> {
    if !query_status().enabled {
        return Ok(());
    }
    let out = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.to_ascii_lowercase().contains("cannot find") {
            anyhow::bail!("schtasks delete failed: {stderr}");
        }
    }
    Ok(())
}

/// Gracefully stops legacy TaskbarX.exe if running (so TaskbarFlow doesn't fight it for taskbar control).
pub fn stop_legacy_taskbarx() {
    let _ = Command::new("taskkill")
        .args(["/IM", "TaskbarX.exe", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

fn decode_xml_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() >= 4 {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    // Heuristic for BOM-less UTF-16LE (`<\0?\0x\0m\0l\0`).
    if bytes.len() >= 4 && bytes[1] == 0 && bytes[3] == 0 {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn parse_xml_delay(xml: &str) -> Option<u32> {
    let start = xml.find("<Delay>PT")? + "<Delay>PT".len();
    let rest = &xml[start..];
    let end = rest.find("</Delay>")?;
    let body = &rest[..end];

    let mut total: u32 = 0;
    let mut num: u32 = 0;
    let mut has_digits = false;
    for ch in body.chars() {
        if let Some(d) = ch.to_digit(10) {
            num = num.saturating_mul(10).saturating_add(d);
            has_digits = true;
        } else if has_digits {
            match ch {
                'H' => total = total.saturating_add(num.saturating_mul(3600)),
                'M' => total = total.saturating_add(num.saturating_mul(60)),
                'S' => total = total.saturating_add(num),
                _ => return None,
            }
            num = 0;
            has_digits = false;
        } else {
            return None;
        }
    }
    if has_digits { None } else { Some(total) }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_uses_normal_priority_for_mouse_hooks() {
        let xml = build_task_xml(Path::new(r"C:\Tools\TaskbarFlow.exe"), 3);
        assert!(xml.contains("<Priority>4</Priority>"));
        assert!(!xml.contains("<Priority>7</Priority>"));
        assert!(xml.contains("<Delay>PT3S</Delay>"));
    }

    #[test]
    fn parses_delay_from_task_xml() {
        assert_eq!(parse_xml_delay("<Delay>PT5S</Delay>"), Some(5));
        assert_eq!(parse_xml_delay("<Delay>PT0S</Delay>"), Some(0));
        assert_eq!(parse_xml_delay("<Delay>PT1M30S</Delay>"), Some(90));
        assert_eq!(parse_xml_delay("<Delay>PT2M</Delay>"), Some(120));
        assert_eq!(parse_xml_delay("<NoDelay/>"), None);
    }

    #[test]
    fn decodes_utf16le_xml_output() {
        let mut raw = vec![0xFFu8, 0xFE];
        for u in "<Delay>PT7S</Delay>".encode_utf16() {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        let decoded = decode_xml_bytes(&raw);
        assert_eq!(parse_xml_delay(&decoded), Some(7));
    }
}
