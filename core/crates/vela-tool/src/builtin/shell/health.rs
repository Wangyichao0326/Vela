//! Best-effort process activity snapshots used by the shell watchdog.

#[cfg(windows)]
use windows::System::Diagnostics::ProcessDiagnosticInfo;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ProcessSample {
    pub(super) alive: Option<bool>,
    pub(super) cpu: Option<u64>,
    pub(super) io: Option<u64>,
}

#[cfg(target_os = "linux")]
pub(super) fn sample(pid: Option<u32>) -> ProcessSample {
    use std::fs;

    let Some(pid) = pid else {
        return ProcessSample::default();
    };
    let Some((_, root_group, _)) = linux_stat(pid) else {
        return ProcessSample {
            alive: Some(false),
            ..ProcessSample::default()
        };
    };
    let mut sample = ProcessSample {
        alive: Some(false),
        cpu: Some(0),
        io: Some(0),
    };
    let Ok(entries) = fs::read_dir("/proc") else {
        return ProcessSample::default();
    };
    for entry in entries.flatten() {
        let Ok(candidate) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Some((state, process_group, cpu)) = linux_stat(candidate) else {
            continue;
        };
        if process_group != root_group {
            continue;
        }
        if !matches!(state, 'Z' | 'X' | 'x') {
            sample.alive = Some(true);
        }
        sample.cpu = sample.cpu.map(|total| total.saturating_add(cpu));
        let io = fs::read_to_string(format!("/proc/{candidate}/io"))
            .ok()
            .and_then(|text| {
                let mut read = None;
                let mut written = None;
                for line in text.lines() {
                    if let Some(value) = line.strip_prefix("rchar:") {
                        read = value.trim().parse::<u64>().ok();
                    } else if let Some(value) = line.strip_prefix("wchar:") {
                        written = value.trim().parse::<u64>().ok();
                    }
                }
                Some(read?.saturating_add(written?))
            });
        if let Some(io) = io {
            sample.io = sample.io.map(|total| total.saturating_add(io));
        } else {
            sample.io = None;
        }
    }
    sample
}

#[cfg(target_os = "linux")]
fn linux_stat(pid: u32) -> Option<(char, u32, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = text.rfind(')')?;
    let mut fields = text.get(close + 1..)?.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _parent = fields.next()?;
    let process_group = fields.next()?.parse().ok()?;
    let _session = fields.next()?;
    for _ in 0..7 {
        fields.next()?;
    }
    let user = fields.next()?.parse::<u64>().ok()?;
    let system = fields.next()?.parse::<u64>().ok()?;
    Some((state, process_group, user.saturating_add(system)))
}

#[cfg(target_os = "macos")]
pub(super) fn sample(pid: Option<u32>) -> ProcessSample {
    use std::process::Command;

    let Some(pid) = pid else {
        return ProcessSample::default();
    };
    let Ok(output) = Command::new("/bin/ps")
        .args(["-axo", "pid=,pgid=,state=,time="])
        .output()
    else {
        return ProcessSample::default();
    };
    if !output.status.success() {
        return ProcessSample::default();
    }
    let mut alive = false;
    let mut cpu = 0_u64;
    let mut found = false;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let (Some(_pid), Some(group), Some(state), Some(time)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if group.parse::<u32>().ok() != Some(pid) {
            continue;
        }
        found = true;
        if !state.starts_with('Z') {
            alive = true;
        }
        if let Some(counter) = parse_ps_time(time) {
            cpu = cpu.saturating_add(counter);
        }
    }
    ProcessSample {
        alive: Some(alive),
        cpu: found.then_some(cpu),
        io: None,
    }
}

#[cfg(target_os = "macos")]
fn parse_ps_time(raw: &str) -> Option<u64> {
    let (days, time) = raw.split_once('-').unwrap_or(("0", raw));
    let parts = time.split(':').collect::<Vec<_>>();
    let last = parts.last()?;
    let (whole_seconds, fraction) = last.split_once('.').unwrap_or((last, ""));
    let mut seconds = days.parse::<u64>().ok()?.checked_mul(86_400)?;
    for (index, part) in parts.iter().take(parts.len().saturating_sub(1)).enumerate() {
        let component = part.parse::<u64>().ok()?;
        let multiplier = if parts.len() == 3 && index == 0 {
            3_600
        } else {
            60
        };
        seconds = seconds.checked_add(component.checked_mul(multiplier)?)?;
    }
    seconds = seconds.checked_add(whole_seconds.parse::<u64>().ok()?)?;
    let fraction = format!("{fraction:0<2}");
    seconds
        .checked_mul(100)?
        .checked_add(fraction.get(..2)?.parse::<u64>().ok()?)
}

#[cfg(windows)]
pub(super) fn sample(pid: Option<u32>) -> ProcessSample {
    use std::collections::HashMap;

    let Some(pid) = pid else {
        return ProcessSample::default();
    };
    let Ok(processes) = ProcessDiagnosticInfo::GetForProcesses().and_then(|list| list.First())
    else {
        return ProcessSample::default();
    };

    // Index the snapshot once, then query counters only for the shell and its descendants.
    let mut children = HashMap::<u32, Vec<_>>::new();
    let mut pending = Vec::new();
    for process in processes {
        let Ok(id) = process.ProcessId() else {
            continue;
        };
        if id == pid {
            pending.push((id, process));
        } else if let Ok(parent) = process.Parent().and_then(|p| p.ProcessId()) {
            children.entry(parent).or_default().push((id, process));
        }
    }
    if pending.is_empty() {
        return ProcessSample {
            alive: Some(false),
            ..ProcessSample::default()
        };
    }

    let mut aggregate = ProcessSample {
        alive: Some(true),
        cpu: Some(0),
        io: Some(0),
    };
    while let Some((id, process)) = pending.pop() {
        if let Some(descendants) = children.remove(&id) {
            pending.extend(descendants);
        }
        aggregate.cpu = aggregate
            .cpu
            .zip(windows_cpu_time(&process))
            .map(|(total, cpu)| total.saturating_add(cpu));
        aggregate.io = aggregate
            .io
            .zip(windows_io_bytes(&process))
            .map(|(total, io)| total.saturating_add(io));
    }
    aggregate
}

#[cfg(windows)]
fn windows_cpu_time(process: &ProcessDiagnosticInfo) -> Option<u64> {
    let report = process.CpuUsage().ok()?.GetReport().ok()?;
    let kernel = u64::try_from(report.KernelTime().ok()?.Duration).ok()?;
    let user = u64::try_from(report.UserTime().ok()?.Duration).ok()?;
    Some(kernel.saturating_add(user))
}

#[cfg(windows)]
fn windows_io_bytes(process: &ProcessDiagnosticInfo) -> Option<u64> {
    let report = process.DiskUsage().ok()?.GetReport().ok()?;
    let read = u64::try_from(report.BytesReadCount().ok()?).ok()?;
    let written = u64::try_from(report.BytesWrittenCount().ok()?).ok()?;
    Some(read.saturating_add(written))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn sample(_pid: Option<u32>) -> ProcessSample {
    ProcessSample::default()
}

#[cfg(all(test, windows))]
mod tests {
    use std::process::{Command, Stdio};

    use super::sample;

    #[test]
    fn missing_pid_leaves_activity_unknown() {
        let unknown = sample(None);
        assert_eq!((unknown.alive, unknown.cpu, unknown.io), (None, None, None));
    }

    #[test]
    fn windows_reports_counters_only_while_the_shell_is_running() -> std::io::Result<()> {
        // Keep the shell waiting for input until wait() closes its stdin.
        let mut shell = Command::new("cmd.exe")
            .args(["/D", "/Q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let pid = shell.id();
        let running = sample(Some(pid));
        shell.wait()?;
        let exited = sample(Some(pid));

        assert_eq!(running.alive, Some(true));
        assert!(running.cpu.is_some() && running.io.is_some(), "{running:?}");
        assert_eq!(
            (exited.alive, exited.cpu, exited.io),
            (Some(false), None, None)
        );
        Ok(())
    }
}
