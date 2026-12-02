//! Non-DAP `gdb -batch` fallback backend for one-shot `debug crash` snapshots.
//!
//! Used on hosts where `lldb-dap` is absent and the installed `gdb` is older
//! than version 14 (no `--interpreter=dap`). The target debuggee stays inside
//! the session's `heel` sandbox while host `gdb -nx -nh -batch` attaches to its
//! real host PID, releases the sandboxed target's stdin gate once attached,
//! runs until crash or exit, and captures structured crash diagnostics.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aither_dap::{CrashFrame, CrashOutcome, CrashSnapshot, DebugToolError, RegisterValue};
use aither_sandbox::{Job, JobStatus, Jobs};
use async_lock::Mutex;
use futures_lite::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::debug::broker::{collect_crash_job_streams, parse_disassembly_lines};

const MARKER_ATTACHED: &str = "===MAY_GDB_ATTACHED===";
const MARKER_STATE: &str = "===MAY_CRASH_STATE===";
const MARKER_BT: &str = "===MAY_CRASH_BT===";
const MARKER_REGS: &str = "===MAY_CRASH_REGS===";
const MARKER_DISASM: &str = "===MAY_CRASH_DISASM===";
const MARKER_END: &str = "===MAY_CRASH_END===";

/// Upper bound on bytes retained from `gdb -batch` stdout or stderr.
const MAX_GDB_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

/// Maximum general-purpose registers extracted from `info registers`.
const MAX_GDB_REGISTERS: usize = 40;

/// Runs a one-shot `gdb -batch` crash capture against an already-spawned,
/// stdin-gated sandboxed target job and tears down both GDB and the target job.
///
/// # Errors
///
/// Returns [`DebugToolError`] if spawning host `gdb` fails or if GDB fails to
/// attach to `host_attach_pid` (for example due to `ptrace` restrictions).
pub(crate) async fn run_gdb_batch_crash(
    gdb_path: &Path,
    host_attach_pid: u32,
    job: &Job,
    jobs: &Jobs,
    program: &str,
    disasm_lines: usize,
    timeout: Duration,
) -> Result<CrashSnapshot, DebugToolError> {
    let args = build_gdb_batch_args(host_attach_pid, disasm_lines);
    let mut child = async_process::Command::new(gdb_path)
        .args(&args)
        .env("NO_COLOR", "1")
        .stdin(async_process::Stdio::null())
        .stdout(async_process::Stdio::piped())
        .stderr(async_process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| {
            DebugToolError::request_failed(format!(
                "failed to start host gdb `{}` for crash capture: {err}",
                gdb_path.display()
            ))
        })?;

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.status().await;
        let _ = jobs.kill(job.pid()).await;
        return Err(DebugToolError::request_failed(
            "host gdb stdout pipe unavailable",
        ));
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.status().await;
        let _ = jobs.kill(job.pid()).await;
        return Err(DebugToolError::request_failed(
            "host gdb stderr pipe unavailable",
        ));
    };

    let child_slot = Arc::new(Mutex::new(Some(child)));
    let run_child_slot = Arc::clone(&child_slot);

    let run_fut = async move {
        let read_stdout = async {
            let mut reader = BufReader::new(stdout);
            let mut collected = Vec::new();
            let mut line = Vec::new();
            let mut gate_released = false;
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if !gate_released
                            && line
                                .windows(MARKER_ATTACHED.len())
                                .any(|window| window == MARKER_ATTACHED.as_bytes())
                        {
                            gate_released = true;
                            let _ = job.input(b"\n".to_vec()).await;
                        }
                        if collected.len() < MAX_GDB_OUTPUT_BYTES {
                            let remaining = MAX_GDB_OUTPUT_BYTES - collected.len();
                            let take = line.len().min(remaining);
                            collected.extend_from_slice(&line[..take]);
                        }
                    }
                }
            }
            collected
        };

        let read_stderr = async {
            let mut reader = stderr;
            let mut collected = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if collected.len() < MAX_GDB_OUTPUT_BYTES {
                            let remaining = MAX_GDB_OUTPUT_BYTES - collected.len();
                            let take = n.min(remaining);
                            collected.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
            collected
        };

        let (stdout_bytes, stderr_bytes) =
            futures_lite::future::zip(read_stdout, read_stderr).await;
        let taken = run_child_slot.lock().await.take();
        if let Some(mut running) = taken {
            let _ = running.status().await;
        }
        Some((stdout_bytes, stderr_bytes))
    };

    let timeout_fut = async {
        async_io::Timer::after(timeout).await;
        None
    };

    let Some((stdout_bytes, stderr_bytes)) = futures_lite::future::or(run_fut, timeout_fut).await
    else {
        let taken = child_slot.lock().await.take();
        if let Some(mut running) = taken {
            let _ = running.kill();
            let _ = running.status().await;
        }
        let (target_stdout, target_stderr) = collect_crash_job_streams(jobs, job, false).await;
        return Ok(CrashSnapshot {
            program: program.to_owned(),
            debugger: Some("gdb-batch".to_owned()),
            outcome: CrashOutcome::TimedOut {
                timeout_ms: timeout.as_millis().try_into().unwrap_or(u64::MAX),
            },
            pc: None,
            fault_address: None,
            faulting_thread: None,
            frames: Vec::new(),
            source_snippet: None,
            registers: Vec::new(),
            disassembly: Vec::new(),
            stdout: target_stdout,
            stderr: target_stderr,
        });
    };

    let gdb_stdout = String::from_utf8_lossy(&stdout_bytes);
    let gdb_stderr = String::from_utf8_lossy(&stderr_bytes);
    let fallback_exit_code = match job.info().await.status {
        JobStatus::Completed { exit_code, .. } => Some(i64::from(exit_code)),
        _ => None,
    };

    let mut snapshot = match parse_gdb_batch_output(
        program,
        &gdb_stdout,
        &gdb_stderr,
        disasm_lines,
        fallback_exit_code,
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let _ = jobs.kill(job.pid()).await;
            return Err(DebugToolError::request_failed(err));
        }
    };

    let already_exited = matches!(snapshot.outcome, CrashOutcome::Exited { .. });
    let (target_stdout, target_stderr) = collect_crash_job_streams(jobs, job, already_exited).await;
    snapshot.stdout = target_stdout;
    snapshot.stderr = target_stderr;
    Ok(snapshot)
}

fn build_gdb_batch_args(host_attach_pid: u32, disasm_lines: usize) -> Vec<String> {
    let mut args = vec![
        "-nx".to_owned(),
        "-nh".to_owned(),
        "-batch".to_owned(),
        "-iex".to_owned(),
        "set pagination off".to_owned(),
        "-iex".to_owned(),
        "set confirm off".to_owned(),
        "-iex".to_owned(),
        "set width 0".to_owned(),
        "-iex".to_owned(),
        "set print elements 64".to_owned(),
        "-iex".to_owned(),
        "set style enabled off".to_owned(),
        "-p".to_owned(),
        host_attach_pid.to_string(),
        "-ex".to_owned(),
        format!("echo {MARKER_ATTACHED}\\n"),
        "-ex".to_owned(),
        "continue".to_owned(),
        "-ex".to_owned(),
        format!("echo \\n{MARKER_STATE}\\n"),
        "-ex".to_owned(),
        "printf \"THREAD=%d\\n\", $_thread".to_owned(),
        "-ex".to_owned(),
        "echo PC:\\n".to_owned(),
        "-ex".to_owned(),
        "p/x $pc".to_owned(),
        "-ex".to_owned(),
        "echo SIGNO:\\n".to_owned(),
        "-ex".to_owned(),
        "p $_siginfo.si_signo".to_owned(),
        "-ex".to_owned(),
        "echo SI_ADDR:\\n".to_owned(),
        "-ex".to_owned(),
        "p/x $_siginfo._sifields._sigfault.si_addr".to_owned(),
        "-ex".to_owned(),
        format!("echo \\n{MARKER_BT}\\n"),
        "-ex".to_owned(),
        "bt 32".to_owned(),
        "-ex".to_owned(),
        format!("echo \\n{MARKER_REGS}\\n"),
        "-ex".to_owned(),
        "info registers".to_owned(),
        "-ex".to_owned(),
        format!("echo \\n{MARKER_DISASM}\\n"),
    ];
    if disasm_lines > 0 {
        args.push("-ex".to_owned());
        args.push(format!("x/{disasm_lines}i $pc"));
    }
    args.push("-ex".to_owned());
    args.push(format!("echo \\n{MARKER_END}\\n"));
    args
}

/// Parses `gdb -batch` stdout and stderr into a structured [`CrashSnapshot`].
///
/// # Errors
///
/// Returns an actionable error message when GDB failed to attach to the target
/// and neither a crash signal nor a process exit was observed.
pub fn parse_gdb_batch_output(
    program: &str,
    stdout: &str,
    stderr: &str,
    disasm_lines: usize,
    fallback_exit_code: Option<i64>,
) -> Result<CrashSnapshot, String> {
    let after_attached = stdout
        .split_once(MARKER_ATTACHED)
        .map_or(stdout, |(_, rest)| rest);
    let body = after_attached
        .split_once(MARKER_END)
        .map_or(after_attached, |(before, _)| before);

    let run_section =
        slice_before_any(body, &[MARKER_STATE, MARKER_BT, MARKER_REGS, MARKER_DISASM]);
    let state_section =
        extract_section(body, MARKER_STATE, &[MARKER_BT, MARKER_REGS, MARKER_DISASM]);
    let bt_section = extract_section(body, MARKER_BT, &[MARKER_REGS, MARKER_DISASM]);
    let regs_section = extract_section(body, MARKER_REGS, &[MARKER_DISASM]);
    let disasm_section = extract_section(body, MARKER_DISASM, &[]);

    let run = parse_run_section(run_section);
    let state = parse_state_section(state_section);
    let mut frames = parse_backtrace_section(bt_section);
    let registers = parse_registers_section(regs_section);
    let disassembly = if disasm_lines > 0 {
        parse_disassembly_lines(disasm_section, disasm_lines)
    } else {
        Vec::new()
    };

    let pc = state.pc.or_else(|| {
        registers
            .iter()
            .find(|reg| matches!(reg.name.to_ascii_lowercase().as_str(), "pc" | "rip" | "eip"))
            .map(|reg| reg.value.clone())
    });

    if let Some(first) = frames.first_mut()
        && first.index == 0
        && first.address.is_none()
    {
        first.address.clone_from(&pc);
    }

    let outcome = if let Some(outcome) = run.outcome {
        outcome
    } else if has_attach_error(stderr) {
        return Err(format_gdb_attach_error(stderr));
    } else if let Some(signo) = state.signo {
        CrashOutcome::Crashed {
            signal: signal_name_from_number(signo),
            detail: None,
        }
    } else if !frames.is_empty() || pc.is_some() {
        CrashOutcome::Crashed {
            signal: "stopped".to_owned(),
            detail: None,
        }
    } else if let Some(exit_code) = fallback_exit_code {
        CrashOutcome::Exited {
            exit_code: Some(exit_code),
        }
    } else {
        return Err(format_gdb_attach_error(stderr));
    };

    if matches!(outcome, CrashOutcome::Exited { .. }) {
        return Ok(CrashSnapshot {
            program: program.to_owned(),
            debugger: Some("gdb-batch".to_owned()),
            outcome,
            pc: None,
            fault_address: None,
            faulting_thread: None,
            frames: Vec::new(),
            source_snippet: None,
            registers: Vec::new(),
            disassembly: Vec::new(),
            stdout: None,
            stderr: None,
        });
    }

    let fault_address = match &outcome {
        CrashOutcome::Crashed { signal, .. } if is_memory_fault_signal(signal, state.signo) => {
            state.si_addr
        }
        _ => None,
    };
    let faulting_thread = run.thread_label.or(state.thread_id);

    Ok(CrashSnapshot {
        program: program.to_owned(),
        debugger: Some("gdb-batch".to_owned()),
        outcome,
        pc,
        fault_address,
        faulting_thread,
        frames,
        source_snippet: None,
        registers,
        disassembly,
        stdout: None,
        stderr: None,
    })
}

fn slice_before_any<'a>(text: &'a str, markers: &[&str]) -> &'a str {
    let mut end = text.len();
    for marker in markers {
        if let Some(idx) = text.find(marker) {
            end = end.min(idx);
        }
    }
    text.get(..end).unwrap_or(text)
}

fn extract_section<'a>(text: &'a str, start_marker: &str, next_markers: &[&str]) -> &'a str {
    let Some((_, after)) = text.split_once(start_marker) else {
        return "";
    };
    slice_before_any(after, next_markers)
}

#[derive(Default)]
struct RunSummary {
    outcome: Option<CrashOutcome>,
    thread_label: Option<String>,
}

fn parse_run_section(section: &str) -> RunSummary {
    let mut summary = RunSummary::default();
    for line in section.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((prefix, rest)) = trimmed
            .split_once(" received signal ")
            .or_else(|| trimmed.split_once(" terminated with signal "))
        {
            if let Some(thread) = parse_thread_prefix(prefix) {
                summary.thread_label = Some(thread);
            }
            let (signal_raw, detail_raw) = rest
                .split_once(',')
                .map_or((rest, None), |(sig, detail)| (sig, Some(detail)));
            let signal = signal_raw.trim().trim_end_matches('.').to_owned();
            let detail = detail_raw
                .map(|d| d.trim().trim_end_matches('.').to_owned())
                .filter(|d| !d.is_empty());
            if !signal.is_empty() {
                summary.outcome = Some(CrashOutcome::Crashed { signal, detail });
            }
            continue;
        }
        if trimmed.contains("exited normally") {
            summary.outcome = Some(CrashOutcome::Exited { exit_code: Some(0) });
            continue;
        }
        if let Some((_, after)) = trimmed.split_once("exited with code ") {
            let token = after.split_whitespace().next().unwrap_or("");
            summary.outcome = Some(CrashOutcome::Exited {
                exit_code: parse_gdb_exit_code(token),
            });
        }
    }
    summary
}

fn parse_thread_prefix(prefix: &str) -> Option<String> {
    let rest = prefix.trim().strip_prefix("Thread ")?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let id = parts.next()?.trim();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let name = parts
        .next()
        .map(|raw| raw.trim().trim_matches('"').trim())
        .filter(|n| !n.is_empty());
    Some(name.map_or_else(|| format!("#{id}"), |label| format!("#{id} ({label})")))
}

fn parse_gdb_exit_code(token: &str) -> Option<i64> {
    let clean = token.trim().trim_end_matches([']', '.', ')']);
    if clean.is_empty() {
        return None;
    }
    if let Some(hex) = clean
        .strip_prefix("0x")
        .or_else(|| clean.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16).ok();
    }
    if clean.starts_with('0') && clean.len() > 1 {
        i64::from_str_radix(clean, 8).ok()
    } else {
        clean.parse::<i64>().ok()
    }
}

#[derive(Default)]
struct StateValues {
    thread_id: Option<String>,
    pc: Option<String>,
    signo: Option<i64>,
    si_addr: Option<String>,
}

#[derive(Clone, Copy)]
enum PendingStateField {
    Pc,
    Signo,
    SiAddr,
}

fn parse_state_section(section: &str) -> StateValues {
    let mut values = StateValues::default();
    let mut pending: Option<PendingStateField> = None;

    for line in section.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("THREAD=") {
            let id = val.trim();
            if !id.is_empty() && id != "0" && id.bytes().all(|b| b.is_ascii_digit()) {
                values.thread_id = Some(format!("#{id}"));
            }
            pending = None;
            continue;
        }
        if trimmed == "PC:" {
            pending = Some(PendingStateField::Pc);
            continue;
        }
        if trimmed == "SIGNO:" {
            pending = Some(PendingStateField::Signo);
            continue;
        }
        if trimmed == "SI_ADDR:" {
            pending = Some(PendingStateField::SiAddr);
            continue;
        }
        let Some(rhs) = extract_gdb_print_value(trimmed) else {
            continue;
        };
        match pending.take() {
            Some(PendingStateField::Pc) => {
                if is_hex_literal(rhs) {
                    values.pc = Some(rhs.to_owned());
                }
            }
            Some(PendingStateField::Signo) => {
                values.signo = rhs.parse::<i64>().ok();
            }
            Some(PendingStateField::SiAddr) => {
                if is_hex_literal(rhs) {
                    values.si_addr = Some(rhs.to_owned());
                }
            }
            None => {
                if values.pc.is_none() && is_hex_literal(rhs) {
                    values.pc = Some(rhs.to_owned());
                } else if values.signo.is_none()
                    && let Ok(sig) = rhs.parse::<i64>()
                {
                    values.signo = Some(sig);
                } else if values.si_addr.is_none() && is_hex_literal(rhs) {
                    values.si_addr = Some(rhs.to_owned());
                }
            }
        }
    }

    values
}

fn extract_gdb_print_value(line: &str) -> Option<&str> {
    let after_dollar = line.strip_prefix('$')?;
    let (num, rhs) = after_dollar.split_once('=')?;
    let num = num.trim();
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rhs.split_whitespace().next()
}

fn is_hex_literal(token: &str) -> bool {
    let Some(digits) = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
    else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_backtrace_section(section: &str) -> Vec<CrashFrame> {
    let mut logical_lines: Vec<String> = Vec::new();
    for line in section.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("No stack")
            || trimmed.starts_with("Backtrace stopped")
        {
            continue;
        }
        if trimmed.starts_with('#') {
            logical_lines.push(trimmed.to_owned());
        } else if let Some(last) = logical_lines.last_mut() {
            last.push(' ');
            last.push_str(trimmed);
        }
    }

    logical_lines
        .iter()
        .filter_map(|line| parse_backtrace_frame(line))
        .collect()
}

fn parse_backtrace_frame(line: &str) -> Option<CrashFrame> {
    let after_hash = line.strip_prefix('#')?;
    let (idx_str, rest) = after_hash.split_once(char::is_whitespace)?;
    let index = idx_str.parse::<usize>().ok()?;
    let mut rest = rest.trim_start();

    let mut address = None;
    if rest.starts_with("0x") || rest.starts_with("0X") {
        let (addr, after_addr) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if is_hex_literal(addr) {
            address = Some(addr.to_owned());
            rest = after_addr.trim_start();
            if let Some(after_in) = rest.strip_prefix("in ") {
                rest = after_in.trim_start();
            }
        }
    }

    let (before_at, file, line_num) = if let Some((before, loc)) = rest.rsplit_once(" at ") {
        let loc = loc.trim();
        let (file, line_num) = match loc.rsplit_once(':') {
            Some((path, num_str)) => match num_str.parse::<u32>() {
                Ok(num) if num > 0 => (Some(path.to_owned()), Some(num)),
                _ => (Some(loc.to_owned()), None),
            },
            None => (Some(loc.to_owned()), None),
        };
        (before.trim_end(), file, line_num)
    } else {
        (rest, None, None)
    };

    let (before_from, module) = if let Some((before, mod_path)) = before_at.rsplit_once(" from ") {
        let module = mod_path.trim();
        (
            before.trim_end(),
            (!module.is_empty()).then(|| module.to_owned()),
        )
    } else {
        (before_at, None)
    };

    let symbol = strip_gdb_arg_list(before_from.trim());
    let symbol = if symbol.is_empty() {
        "<unknown>".to_owned()
    } else {
        symbol.to_owned()
    };

    Some(CrashFrame {
        index,
        address,
        symbol,
        module,
        file,
        line: line_num,
    })
}

fn strip_gdb_arg_list(raw: &str) -> &str {
    if !raw.ends_with(')') {
        return raw;
    }
    let mut depth = 0usize;
    let mut open_idx = None;
    for (idx, ch) in raw.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    open_idx = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(idx) = open_idx else {
        return raw;
    };
    let prefix = raw.get(..idx).unwrap_or(raw);
    if prefix.ends_with(char::is_whitespace) {
        prefix.trim_end()
    } else {
        raw
    }
}

fn parse_registers_section(section: &str) -> Vec<RegisterValue> {
    let mut registers = Vec::new();
    for line in section.lines() {
        if registers.len() >= MAX_GDB_REGISTERS {
            break;
        }
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next() else {
            continue;
        };
        let valid_name = name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        let valid_value = is_hex_literal(value) || value.parse::<i64>().is_ok();
        if !valid_name || !valid_value {
            continue;
        }
        registers.push(RegisterValue {
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }
    registers
}

fn is_memory_fault_signal(signal: &str, signo: Option<i64>) -> bool {
    let upper = signal.to_ascii_uppercase();
    upper.starts_with("SIGSEGV")
        || upper.starts_with("SIGBUS")
        || upper.starts_with("SIGFPE")
        || upper.starts_with("SIGILL")
        || upper.starts_with("EXC_BAD_ACCESS")
        || matches!(signo, Some(4 | 7 | 8 | 10 | 11))
}

fn signal_name_from_number(signo: i64) -> String {
    match signo {
        4 => "SIGILL".to_owned(),
        5 => "SIGTRAP".to_owned(),
        6 => "SIGABRT".to_owned(),
        7 => "SIGBUS".to_owned(),
        8 => "SIGFPE".to_owned(),
        9 => "SIGKILL".to_owned(),
        11 => "SIGSEGV".to_owned(),
        13 => "SIGPIPE".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("signal {other}"),
    }
}

fn has_attach_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("operation not permitted")
        || lower.contains("permission denied")
        || lower.contains("ptrace:")
        || lower.contains("could not attach to process")
        || (lower.contains("attaching to process") && lower.contains("failed"))
}

fn format_gdb_attach_error(stderr: &str) -> String {
    let snippet = stderr.trim();
    if snippet.is_empty() {
        "gdb -batch exited without observing a crash signal or target exit".to_owned()
    } else {
        format!("gdb -batch failed to capture target crash: {snippet}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_x86_64_sigsegv_crash_with_symbols_registers_and_disasm() {
        let stdout = "\
Attaching to process 4242
Reading symbols from /tmp/segfault_bin...
===MAY_GDB_ATTACHED===
Continuing.

Thread 1 \"segfault_bin\" received signal SIGSEGV, Segmentation fault.
0x0000555555555149 in boom (p=0x0) at segfault.c:3
3\t    return *p;

===MAY_CRASH_STATE===
THREAD=1
PC:
$1 = 0x555555555149
SIGNO:
$2 = 11
SI_ADDR:
$3 = 0x0

===MAY_CRASH_BT===
#0  0x0000555555555149 in boom (p=0x0) at segfault.c:3
#1  0x0000555555555178 in main () at segfault.c:8
#2  0x00007ffff7a45d90 in __libc_start_call_main () from /lib/x86_64-linux-gnu/libc.so.6

===MAY_CRASH_REGS===
rax            0x0                 0
rbx            0x7fffffffe4a8      140737488348328
rdi            0x0                 0
rsp            0x7fffffffe388      0x7fffffffe388
rip            0x555555555149      0x555555555149 <boom+16>
eflags         0x10246             [ PF ZF IF RF ]

===MAY_CRASH_DISASM===
=> 0x555555555149 <boom+16>:\tmov    (%rax),%eax
   0x55555555514b <boom+18>:\tpop    %rbp
   0x55555555514c <boom+19>:\tret

===MAY_CRASH_END===
";
        let snapshot =
            parse_gdb_batch_output("./segfault_bin", stdout, "", 8, None).expect("parse crash");
        assert_eq!(snapshot.program, "./segfault_bin");
        assert_eq!(snapshot.debugger.as_deref(), Some("gdb-batch"));
        assert_eq!(
            snapshot.outcome,
            CrashOutcome::Crashed {
                signal: "SIGSEGV".to_owned(),
                detail: Some("Segmentation fault".to_owned()),
            }
        );
        assert_eq!(snapshot.pc.as_deref(), Some("0x555555555149"));
        assert_eq!(snapshot.fault_address.as_deref(), Some("0x0"));
        assert_eq!(
            snapshot.faulting_thread.as_deref(),
            Some("#1 (segfault_bin)")
        );
        assert_eq!(snapshot.frames.len(), 3);
        assert_eq!(snapshot.frames[0].index, 0);
        assert_eq!(snapshot.frames[0].symbol, "boom");
        assert_eq!(
            snapshot.frames[0].address.as_deref(),
            Some("0x0000555555555149")
        );
        assert_eq!(snapshot.frames[0].file.as_deref(), Some("segfault.c"));
        assert_eq!(snapshot.frames[0].line, Some(3));
        assert_eq!(snapshot.frames[2].symbol, "__libc_start_call_main");
        assert_eq!(
            snapshot.frames[2].module.as_deref(),
            Some("/lib/x86_64-linux-gnu/libc.so.6")
        );
        assert_eq!(snapshot.registers.len(), 6);
        assert_eq!(snapshot.registers[0].name, "rax");
        assert_eq!(snapshot.registers[0].value, "0x0");
        assert_eq!(snapshot.registers[4].name, "rip");
        assert_eq!(snapshot.disassembly.len(), 3);
        assert!(snapshot.disassembly[0].current);
        assert_eq!(snapshot.disassembly[0].address, "0x555555555149");
        assert_eq!(
            snapshot.disassembly[0].symbol_offset.as_deref(),
            Some("<boom+16>")
        );
    }

    #[test]
    fn parses_normal_and_nonzero_exits() {
        let normal = "\
===MAY_GDB_ATTACHED===
Continuing.
[Inferior 1 (process 1234) exited normally]

===MAY_CRASH_STATE===
PC:
SIGNO:
SI_ADDR:
===MAY_CRASH_BT===
===MAY_CRASH_REGS===
===MAY_CRASH_DISASM===
===MAY_CRASH_END===
";
        let ok = parse_gdb_batch_output("./ok", normal, "No registers.\nNo stack.\n", 8, None)
            .expect("normal exit");
        assert_eq!(ok.outcome, CrashOutcome::Exited { exit_code: Some(0) });
        assert_eq!(ok.frames, [] as [aither_dap::CrashFrame; 0]);
        assert_eq!(ok.registers, [] as [aither_dap::RegisterValue; 0]);
        assert_eq!(ok.disassembly, [] as [aither_dap::DisassemblyLine; 0]);

        let nonzero = "\
===MAY_GDB_ATTACHED===
Continuing.
[Inferior 1 (process 1234) exited with code 01]
===MAY_CRASH_STATE===
===MAY_CRASH_END===
";
        let err_one =
            parse_gdb_batch_output("test.py", nonzero, "", 8, None).expect("nonzero exit 01");
        assert_eq!(err_one.outcome, CrashOutcome::Exited { exit_code: Some(1) });

        // GDB prints exit codes in octal (012 == 10).
        let octal = "\
===MAY_GDB_ATTACHED===
[Inferior 1 (process 1234) exited with code 012]
===MAY_CRASH_END===
";
        let err_ten = parse_gdb_batch_output("./fail", octal, "", 8, None).expect("octal exit 012");
        assert_eq!(
            err_ten.outcome,
            CrashOutcome::Exited {
                exit_code: Some(10)
            }
        );
    }

    #[test]
    fn parses_stripped_handwritten_asm_crash() {
        let stdout = "\
===MAY_GDB_ATTACHED===
Continuing.

Program received signal SIGSEGV, Segmentation fault.
0x00007ffff7fb1042 in ?? () from /tmp/libexpat_asm.so

===MAY_CRASH_STATE===
THREAD=1
PC:
$1 = 0x7ffff7fb1042
SIGNO:
$2 = 11
SI_ADDR:
$3 = 0xdeadbeef

===MAY_CRASH_BT===
#0  0x00007ffff7fb1042 in ?? () from /tmp/libexpat_asm.so
#1  0x00007ffff7fb1010 in ?? ()

===MAY_CRASH_REGS===
rdi            0xdeadbeef          3735928559
rip            0x7ffff7fb1042      0x7ffff7fb1042

===MAY_CRASH_DISASM===
=> 0x7ffff7fb1042:\tmovzbl (%rdi),%eax
   0x7ffff7fb1045:\ttest   %al,%al
   0x7ffff7fb1047:\tje     0x7ffff7fb1060

===MAY_CRASH_END===
";
        let snapshot =
            parse_gdb_batch_output("test_asm.py", stdout, "", 8, None).expect("parse asm crash");
        assert_eq!(
            snapshot.outcome,
            CrashOutcome::Crashed {
                signal: "SIGSEGV".to_owned(),
                detail: Some("Segmentation fault".to_owned()),
            }
        );
        assert_eq!(snapshot.pc.as_deref(), Some("0x7ffff7fb1042"));
        assert_eq!(snapshot.fault_address.as_deref(), Some("0xdeadbeef"));
        assert_eq!(snapshot.faulting_thread.as_deref(), Some("#1"));
        assert_eq!(snapshot.frames.len(), 2);
        assert_eq!(snapshot.frames[0].symbol, "??");
        assert_eq!(
            snapshot.frames[0].module.as_deref(),
            Some("/tmp/libexpat_asm.so")
        );
        assert_eq!(snapshot.frames[0].file, None);
        assert_eq!(snapshot.frames[1].symbol, "??");
        assert_eq!(snapshot.frames[1].module, None);
        assert_eq!(snapshot.disassembly.len(), 3);
        assert!(snapshot.disassembly[0].current);
        assert_eq!(snapshot.disassembly[0].address, "0x7ffff7fb1042");
        assert_eq!(snapshot.disassembly[0].symbol_offset, None);
        assert_eq!(snapshot.disassembly[0].instruction, "movzbl (%rdi),%eax");
    }

    #[test]
    fn suppresses_bogus_fault_address_for_sigabrt_and_surfaces_ptrace_errors() {
        let sigabrt = "\
===MAY_GDB_ATTACHED===
Program received signal SIGABRT, Aborted.
===MAY_CRASH_STATE===
THREAD=1
PC:
$1 = 0x7ffff7a969fc
SIGNO:
$2 = 6
SI_ADDR:
$3 = 0x3e800001092
===MAY_CRASH_BT===
#0  __pthread_kill_implementation () at ./nptl/pthread_kill.c:44
===MAY_CRASH_END===
";
        let snapshot =
            parse_gdb_batch_output("./abort_bin", sigabrt, "", 4, None).expect("sigabrt");
        assert_eq!(snapshot.fault_address, None);
        assert_eq!(
            snapshot.frames[0].address.as_deref(),
            Some("0x7ffff7a969fc")
        );

        let err = parse_gdb_batch_output(
            "./app",
            "===MAY_GDB_ATTACHED===\n===MAY_CRASH_STATE===\n",
            "Attaching to process 999\nptrace: Operation not permitted.\n",
            8,
            None,
        )
        .unwrap_err();
        assert!(err.contains("Operation not permitted"), "{err}");
    }
}
