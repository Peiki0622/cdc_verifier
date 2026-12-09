//! Safe subprocess runner with dedicated session isolation, per-thread & per-child 3-core CPU
//! affinity cap, bounded-memory pipe draining, and unconditional session / nested-PGID /
//! composable run-token `/proc` tree `SIGKILL` cleanup on both normal exit and timeout.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, Read};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

const HEAD_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
const TAIL_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const PROTO_CAPTURE_BYTES: usize = 256 * 1024;
const PROTO_LINE_MAX_BYTES: usize = 4096;

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("failed to spawn `{program}`: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed while waiting for `{program}`: {source}")]
    Wait {
        program: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamFormalEvidence {
    pub cover_hits: usize,
    pub reached_labels: HashSet<String>,
    pub trace_paths: Vec<String>,
}

impl StreamFormalEvidence {
    fn merge_from(&mut self, other: Self) {
        self.cover_hits = self.cover_hits.saturating_add(other.cover_hits);
        for lbl in other.reached_labels {
            if self.reached_labels.len() < 4096 {
                self.reached_labels.insert(lbl);
            }
        }
        for p in other.trace_paths {
            if self.trace_paths.len() < 64 {
                self.trace_paths.push(p);
            }
        }
    }

    fn observe_line(&mut self, raw: &[u8]) {
        const COVER_TAG: &[u8] = b"Reached cover statement";
        const TRACE_TAG: &[u8] = b"counterexample trace";
        let has_cover = raw.windows(COVER_TAG.len()).any(|w| w == COVER_TAG);
        let has_trace = raw.windows(TRACE_TAG.len()).any(|w| w == TRACE_TAG);
        if !has_cover && !has_trace {
            return;
        }
        let line = String::from_utf8_lossy(raw);
        let line = line.trim_end_matches(['\r', '\n']);
        if has_cover {
            self.cover_hits = self.cover_hits.saturating_add(1);
            if self.reached_labels.len() < 4096 {
                if let Some(lbl) = crate::formal::sby::extract_cover_label(line) {
                    self.reached_labels.insert(lbl.to_string());
                }
            }
        }
        if has_trace && self.trace_paths.len() < 64 {
            if let Some(p) = line.rsplit(": ").next() {
                let trimmed = p.trim();
                if !trimmed.is_empty() {
                    self.trace_paths.push(trimmed.to_string());
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub formal_evidence: StreamFormalEvidence,
}

static RUN_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "linux")]
static CAPPED_CPU_MASK: OnceLock<Option<libc::cpu_set_t>> = OnceLock::new();

#[cfg(target_os = "linux")]
fn compute_capped_mask(max_cores: usize) -> Option<libc::cpu_set_t> {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None;
        }
        if max_cores == 0 {
            return None;
        }
        let mut avail = Vec::new();
        for cpu in 0..libc::CPU_SETSIZE as usize {
            if libc::CPU_ISSET(cpu, &set) {
                avail.push(cpu);
            }
        }
        if avail.is_empty() {
            return None;
        }
        let mut capped: libc::cpu_set_t = std::mem::zeroed();
        let take = max_cores.min(avail.len());
        let start = (std::process::id() as usize).wrapping_mul(max_cores) % avail.len();
        for i in 0..take {
            libc::CPU_SET(avail[(start + i) % avail.len()], &mut capped);
        }
        Some(capped)
    }
}

/// Cap the calling thread (and any threads/processes forked from it) to at most `max_cores` CPUs.
#[cfg(target_os = "linux")]
pub fn enforce_cpu_cap(max_cores: usize) {
    let mask_opt = if max_cores == 3 {
        *CAPPED_CPU_MASK.get_or_init(|| compute_capped_mask(3))
    } else {
        compute_capped_mask(max_cores)
    };
    if let Some(mask) = mask_opt {
        unsafe {
            let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mask);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn enforce_cpu_cap(_max_cores: usize) {}

/// Create and retain a uniquely prefixed witness directory directly under the system
/// temporary directory so concurrent users on a shared `/tmp` do not collide on a fixed parent.
pub fn allocate_witness_dir(kind: &str) -> Result<PathBuf, String> {
    let prefix = format!("cdc-verify-witness-{kind}-");
    let td = tempfile::Builder::new()
        .prefix(&prefix)
        .tempdir()
        .map_err(|e| e.to_string())?;
    Ok(td.keep())
}

/// Stream-validate that `path` is a non-empty regular VCD file containing `$var`, `$enddefinitions`,
/// and at least one `#<digits>` timestamp line, using `O_NONBLOCK` + `fstat` and O(1) bounded memory.
pub fn vcd_has_timestamps(path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut has_var = false;
    let mut has_enddefs = false;
    let mut has_ts = false;
    let mut line = Vec::with_capacity(512);
    loop {
        line.clear();
        let mut overflowed = false;
        loop {
            let Ok(buf) = reader.fill_buf() else {
                return false;
            };
            if buf.is_empty() {
                break;
            }
            if let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
                let take = nl_pos + 1;
                if line.len() + take <= 4096 {
                    line.extend_from_slice(&buf[..take]);
                } else {
                    let rem = 4096usize.saturating_sub(line.len());
                    line.extend_from_slice(&buf[..rem]);
                    overflowed = true;
                }
                reader.consume(take);
                break;
            } else {
                let len = buf.len();
                if line.len() + len <= 4096 {
                    line.extend_from_slice(buf);
                } else {
                    let rem = 4096usize.saturating_sub(line.len());
                    line.extend_from_slice(&buf[..rem]);
                    overflowed = true;
                }
                reader.consume(len);
            }
        }
        if line.is_empty() && !overflowed {
            break;
        }
        if !has_var && line.windows(4).any(|w| w == b"$var") {
            has_var = true;
        }
        if !has_enddefs && line.windows(15).any(|w| w == b"$enddefinitions") {
            has_enddefs = true;
        }
        if !has_ts && !overflowed {
            let trimmed = match line.strip_suffix(b"\n") {
                Some(s) => s.strip_suffix(b"\r").unwrap_or(s),
                None => line.strip_suffix(b"\r").unwrap_or(&line),
            };
            if let Some(digits) = trimmed.strip_prefix(b"#") {
                if !digits.is_empty() && digits.iter().all(|b| b.is_ascii_digit()) {
                    has_ts = true;
                }
            }
        }
        if has_var && has_enddefs && has_ts {
            return true;
        }
    }
    has_var && has_enddefs && has_ts
}

/// Drain `reader` until EOF while capping retained RAM at `head_cap + tail_cap` bytes,
/// preserving `@@CDC_` protocol lines and formal cover/trace evidence across middle-stream truncation.
fn read_bounded_stream<R: Read>(
    mut reader: R,
    head_cap: usize,
    tail_cap: usize,
) -> (String, StreamFormalEvidence) {
    const MAGIC: &[u8; 6] = b"@@CDC_";
    let mut head = Vec::new();
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut truncated = false;
    let mut total_bytes = 0usize;
    let mut line_start = 0usize;
    let mut line_buf: Vec<u8> = Vec::new();
    let mut line_long = false;
    let mut magic_matched = 0usize;
    let mut line_has_proto = false;
    let mut head_straddle_start: Option<usize> = None;
    let mut straddle_spans: VecDeque<(usize, usize)> = VecDeque::new();
    let mut proto_bytes = 0usize;
    let mut proto_ovf_recorded = false;
    let mut proto_entries: Vec<(usize, usize, Vec<u8>, bool)> = Vec::new();
    let mut formal_ev = StreamFormalEvidence::default();
    let mut chunk = [0u8; 16 * 1024];

    let mut flush_line = |lstart: usize,
                          lend: usize,
                          cur_total: usize,
                          lhas_proto: &mut bool,
                          lbuf: &mut Vec<u8>,
                          llong: &mut bool,
                          pbytes: &mut usize,
                          povf: &mut bool,
                          pentries: &mut Vec<(usize, usize, Vec<u8>, bool)>,
                          fev: &mut StreamFormalEvidence| {
        if !*llong && !lbuf.is_empty() {
            fev.observe_line(lbuf);
        }
        if !lbuf.is_empty() && lend > head_cap && *lhas_proto {
            if lstart < head_cap {
                head_straddle_start = Some(lstart);
            }
            let min_keep = cur_total.saturating_sub(tail_cap.saturating_add(PROTO_LINE_MAX_BYTES));
            while straddle_spans.front().is_some_and(|&(_, e)| e <= min_keep) {
                straddle_spans.pop_front();
            }
            if straddle_spans.len() < 4096 {
                straddle_spans.push_back((lstart, lend));
            }
            if *llong || *pbytes + lbuf.len() > PROTO_CAPTURE_BYTES {
                if !*povf {
                    *povf = true;
                    pentries.push((lstart, lend, Vec::new(), true));
                }
            } else {
                *pbytes += lbuf.len();
                pentries.push((lstart, lend, lbuf.clone(), false));
            }
        }
        lbuf.clear();
        *llong = false;
        *lhas_proto = false;
    };

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for (i, &b) in chunk[..n].iter().enumerate() {
                    if !line_has_proto {
                        if b == MAGIC[magic_matched] {
                            magic_matched += 1;
                            if magic_matched == MAGIC.len() {
                                line_has_proto = true;
                                magic_matched = 0;
                            }
                        } else {
                            magic_matched = usize::from(b == MAGIC[0]);
                        }
                    }
                    if !line_long {
                        if line_buf.len() < PROTO_LINE_MAX_BYTES {
                            line_buf.push(b);
                        } else {
                            line_long = true;
                        }
                    }
                    if b == b'\n' {
                        let lend = total_bytes + i + 1;
                        magic_matched = 0;
                        flush_line(
                            line_start,
                            lend,
                            lend,
                            &mut line_has_proto,
                            &mut line_buf,
                            &mut line_long,
                            &mut proto_bytes,
                            &mut proto_ovf_recorded,
                            &mut proto_entries,
                            &mut formal_ev,
                        );
                        line_start = lend;
                    }
                }
                total_bytes += n;

                let mut slice = &chunk[..n];
                if head.len() < head_cap {
                    let take = (head_cap - head.len()).min(slice.len());
                    head.extend_from_slice(&slice[..take]);
                    slice = &slice[take..];
                }
                if !slice.is_empty() {
                    truncated = true;
                    if tail_cap > 0 {
                        if slice.len() >= tail_cap {
                            tail.clear();
                            tail.extend(slice[slice.len() - tail_cap..].iter().copied());
                        } else {
                            let overflow = (tail.len() + slice.len()).saturating_sub(tail_cap);
                            if overflow > 0 {
                                tail.drain(..overflow);
                            }
                            tail.extend(slice.iter().copied());
                        }
                    }
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if !line_buf.is_empty() {
        flush_line(
            line_start,
            total_bytes,
            total_bytes,
            &mut line_has_proto,
            &mut line_buf,
            &mut line_long,
            &mut proto_bytes,
            &mut proto_ovf_recorded,
            &mut proto_entries,
            &mut formal_ev,
        );
    }

    if !truncated {
        return (String::from_utf8_lossy(&head).into_owned(), formal_ev);
    }
    if let Some(hstart) = head_straddle_start {
        head.truncate(hstart.min(head.len()));
    }
    let tail_vec: Vec<u8> = tail.into_iter().collect();
    let tail_start = total_bytes.saturating_sub(tail_vec.len()).max(head_cap);
    let mut mid_proto = String::new();
    let mut mid_ovf = false;
    let mut skip_tail = 0usize;
    for &(s, e) in &straddle_spans {
        if s < tail_start && e > tail_start {
            skip_tail = skip_tail.max((e - tail_start).min(tail_vec.len()));
        }
    }
    for (lstart, lend, lbytes, is_ovf) in proto_entries {
        if lstart < tail_start {
            if lend > tail_start {
                skip_tail = skip_tail.max((lend - tail_start).min(tail_vec.len()));
            }
            if is_ovf {
                mid_ovf = true;
            } else {
                let s = String::from_utf8_lossy(&lbytes);
                mid_proto.push_str(&s);
                if !s.ends_with('\n') {
                    mid_proto.push('\n');
                }
            }
        }
    }
    if mid_ovf {
        mid_proto.push_str("@@CDC_TRUNCATED|protocol_buffer_overflow\n");
    }
    let tail_slice = &tail_vec[skip_tail..];
    let text = if mid_proto.is_empty() {
        format!(
            "{}\n...[output truncated]...\n{}",
            String::from_utf8_lossy(&head),
            String::from_utf8_lossy(tail_slice)
        )
    } else {
        format!(
            "{}\n...[output truncated]...\n{}...[end preserved protocol lines]...\n{}",
            String::from_utf8_lossy(&head),
            mid_proto,
            String::from_utf8_lossy(tail_slice)
        )
    };
    (text, formal_ev)
}

fn proc_has_run_token(proc_dir: &Path, token: &str) -> bool {
    let Ok(env_bytes) = fs::read(proc_dir.join("environ")) else {
        return false;
    };
    const PREFIX: &[u8] = b"CDC_VERIFY_RUN_TOKEN=";
    for entry in env_bytes.split(|&b| b == 0) {
        if let Some(rest) = entry.strip_prefix(PREFIX) {
            if let Ok(s) = std::str::from_utf8(rest) {
                if s.split(',').any(|tok| tok == token) {
                    return true;
                }
            }
        }
    }
    false
}

#[inline]
fn is_protected_id(
    id: libc::pid_t,
    self_pid: libc::pid_t,
    self_pgrp: libc::pid_t,
    self_sid: libc::pid_t,
) -> bool {
    id <= 1 || id == self_pid || id == self_pgrp || id == self_sid
}

fn validate_live_root_pid(
    root_pid: libc::pid_t,
    run_token: Option<&str>,
    my_uid: libc::uid_t,
    self_pid: libc::pid_t,
    self_pgrp: libc::pid_t,
    self_sid: libc::pid_t,
) -> bool {
    if is_protected_id(root_pid, self_pid, self_pgrp, self_sid) {
        return false;
    }
    let pdir = Path::new("/proc").join(root_pid.to_string());
    let Ok(meta) = fs::metadata(&pdir) else {
        return false;
    };
    if meta.uid() != my_uid {
        return false;
    }
    if let Some(tok) = run_token {
        if proc_has_run_token(&pdir, tok) {
            return true;
        }
    }
    let Ok(stat) = fs::read_to_string(pdir.join("stat")) else {
        return false;
    };
    let Some(rparen) = stat.rfind(')') else {
        return false;
    };
    let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
    if fields.len() < 4 {
        return false;
    }
    let (Ok(ppid), Ok(pgrp), Ok(sid)) = (
        fields[1].parse::<libc::pid_t>(),
        fields[2].parse::<libc::pid_t>(),
        fields[3].parse::<libc::pid_t>(),
    ) else {
        return false;
    };
    if is_protected_id(pgrp, self_pid, self_pgrp, self_sid)
        || is_protected_id(sid, self_pid, self_pgrp, self_sid)
    {
        return false;
    }
    // Both token-bearing zombies and tokenless direct invocations must be direct session-leader
    // children owned by `self_pid` (`ppid == self_pid && sid == root_pid`), never an unrelated
    // same-UID session leader.
    ppid == self_pid && sid == root_pid
}

/// Collect all live PIDs and PGIDs belonging to session `root_pid` (when `seed_root` is true),
/// transitive descendants, or processes carrying `run_token` in their `CDC_VERIFY_RUN_TOKEN` environment list.
fn scan_session_tree(
    root_pid: libc::pid_t,
    run_token: Option<&str>,
    seed_root: bool,
) -> (HashSet<libc::pid_t>, HashSet<libc::pid_t>) {
    let my_uid = unsafe { libc::geteuid() };
    let self_pid = std::process::id() as libc::pid_t;
    let self_pgrp = unsafe { libc::getpgrp() };
    let self_sid = unsafe { libc::getsid(0) };
    let mut rows: Vec<(libc::pid_t, libc::pid_t, libc::pid_t, libc::pid_t)> = Vec::new();
    let mut children: HashMap<libc::pid_t, Vec<libc::pid_t>> = HashMap::new();
    let mut pgrps: HashMap<libc::pid_t, libc::pid_t> = HashMap::new();
    let mut target_pids: HashSet<libc::pid_t> = HashSet::new();
    let mut target_sids: HashSet<libc::pid_t> = HashSet::new();
    if seed_root && !is_protected_id(root_pid, self_pid, self_pgrp, self_sid) {
        target_pids.insert(root_pid);
        target_sids.insert(root_pid);
    }

    if let Ok(rd) = fs::read_dir("/proc") {
        for ent in rd.flatten() {
            let Ok(name) = ent.file_name().into_string() else {
                continue;
            };
            let Ok(pid) = name.parse::<libc::pid_t>() else {
                continue;
            };
            if is_protected_id(pid, self_pid, self_pgrp, self_sid) {
                continue;
            }
            let Ok(meta) = ent.metadata() else {
                continue;
            };
            if meta.uid() != my_uid {
                continue;
            }
            let pdir = ent.path();
            let Ok(stat) = fs::read_to_string(pdir.join("stat")) else {
                continue;
            };
            let Some(rparen) = stat.rfind(')') else {
                continue;
            };
            let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
            if fields.len() < 4 {
                continue;
            };
            let (Ok(ppid), Ok(pgrp), Ok(sid)) = (
                fields[1].parse::<libc::pid_t>(),
                fields[2].parse::<libc::pid_t>(),
                fields[3].parse::<libc::pid_t>(),
            ) else {
                continue;
            };
            if let Some(tok) = run_token {
                if proc_has_run_token(&pdir, tok) {
                    target_pids.insert(pid);
                    if !is_protected_id(pid, self_pid, self_pgrp, self_sid) {
                        target_sids.insert(pid);
                    }
                    if !is_protected_id(sid, self_pid, self_pgrp, self_sid) {
                        target_sids.insert(sid);
                    }
                }
            }
            rows.push((pid, ppid, pgrp, sid));
            children.entry(ppid).or_default().push(pid);
            pgrps.insert(pid, pgrp);
        }
    }

    loop {
        let prev_len = target_pids.len();
        let snapshot: Vec<libc::pid_t> = target_pids.iter().copied().collect();
        for pid in snapshot {
            if let Some(kids) = children.get(&pid) {
                for &k in kids {
                    if !is_protected_id(k, self_pid, self_pgrp, self_sid) {
                        target_pids.insert(k);
                        target_sids.insert(k);
                    }
                }
            }
        }
        for &(pid, ppid, _, sid) in &rows {
            if !is_protected_id(pid, self_pid, self_pgrp, self_sid)
                && (target_sids.contains(&sid) || target_pids.contains(&ppid))
                && target_pids.insert(pid)
            {
                target_sids.insert(pid);
            }
        }
        if target_pids.len() == prev_len {
            break;
        }
    }

    let mut target_pgids: HashSet<libc::pid_t> = HashSet::new();
    if seed_root && !is_protected_id(root_pid, self_pid, self_pgrp, self_sid) {
        target_pgids.insert(root_pid);
    }
    for &pid in &target_pids {
        if let Some(&pg) = pgrps.get(&pid) {
            if !is_protected_id(pg, self_pid, self_pgrp, self_sid) {
                target_pgids.insert(pg);
            }
        }
    }
    (target_pids, target_pgids)
}

/// Freeze (`SIGSTOP`) then terminate (`SIGKILL`) the entire session and descendant tree rooted at `root_pid`.
pub fn kill_session_tree(root_pid: libc::pid_t) {
    kill_session_tree_with_token(root_pid, None, false);
}

fn kill_session_tree_with_token(
    root_pid: libc::pid_t,
    run_token: Option<&str>,
    child_reaped: bool,
) {
    let my_uid = unsafe { libc::geteuid() };
    let self_pid = std::process::id() as libc::pid_t;
    let self_pgrp = unsafe { libc::getpgrp() };
    let self_sid = unsafe { libc::getsid(0) };
    if is_protected_id(root_pid, self_pid, self_pgrp, self_sid) {
        return;
    }

    let root_valid = !child_reaped
        && validate_live_root_pid(root_pid, run_token, my_uid, self_pid, self_pgrp, self_sid);
    if !root_valid && run_token.is_none() {
        return;
    }
    if root_valid {
        unsafe {
            let _ = libc::killpg(root_pid, libc::SIGSTOP);
        }
    }

    let (mut pids, mut pgids) = scan_session_tree(root_pid, run_token, root_valid);
    if pids.is_empty() && pgids.is_empty() {
        return;
    }

    let mut all_pids = HashSet::new();
    let mut all_pgids = HashSet::new();
    if root_valid {
        all_pgids.insert(root_pid);
    }
    for pass in 0..2 {
        if pass == 1 {
            (pids, pgids) = scan_session_tree(root_pid, run_token, root_valid);
        }
        for &pg in &pgids {
            if !is_protected_id(pg, self_pid, self_pgrp, self_sid) {
                unsafe {
                    let _ = libc::killpg(pg, libc::SIGSTOP);
                }
                all_pgids.insert(pg);
            }
        }
        for &pid in &pids {
            if !is_protected_id(pid, self_pid, self_pgrp, self_sid) {
                unsafe {
                    let _ = libc::kill(pid, libc::SIGSTOP);
                }
                all_pids.insert(pid);
            }
        }
    }
    for &pg in &all_pgids {
        if !is_protected_id(pg, self_pid, self_pgrp, self_sid) {
            unsafe {
                let _ = libc::killpg(pg, libc::SIGKILL);
            }
        }
    }
    for &pid in &all_pids {
        if !is_protected_id(pid, self_pid, self_pgrp, self_sid) {
            unsafe {
                let _ = libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

/// Execute `program` with `args` in an isolated session (`setsid`) under the `<= 3` core cap.
///
/// Stdout and stderr are drained with bounded memory and deadline-bounded channel waits, and all
/// surviving descendants carrying this invocation's composable `CDC_VERIFY_RUN_TOKEN` are reaped
/// unconditionally before returning.
pub fn run_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<CommandOutput, RunnerError> {
    enforce_cpu_cap(3);
    #[cfg(target_os = "linux")]
    let child_mask = *CAPPED_CPU_MASK.get_or_init(|| compute_capped_mask(3));

    let start = Instant::now();
    let run_token = format!(
        "{}_{}",
        std::process::id(),
        RUN_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let inherited_tokens = match std::env::var("CDC_VERIFY_RUN_TOKEN") {
        Ok(prev) if !prev.is_empty() => format!("{prev},{run_token}"),
        _ => run_token.clone(),
    };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("CDC_VERIFY_RUN_TOKEN", &inherited_tokens)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    // SAFETY: `setsid()` and `sched_setaffinity()` are async-signal-safe syscalls.
    unsafe {
        cmd.pre_exec(move || {
            #[cfg(target_os = "linux")]
            if let Some(ref mask) = child_mask {
                let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), mask);
            }
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|source| RunnerError::Spawn {
        program: program.to_string(),
        source,
    })?;
    let child_pid = child.id() as libc::pid_t;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (out_tx, out_rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let s = match stdout_pipe {
            Some(pipe) => read_bounded_stream(pipe, HEAD_CAPTURE_BYTES, TAIL_CAPTURE_BYTES),
            None => (String::new(), StreamFormalEvidence::default()),
        };
        let _ = out_tx.send(s);
    });

    let (err_tx, err_rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let s = match stderr_pipe {
            Some(pipe) => read_bounded_stream(pipe, HEAD_CAPTURE_BYTES, TAIL_CAPTURE_BYTES),
            None => (String::new(), StreamFormalEvidence::default()),
        };
        let _ = err_tx.send(s);
    });

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    kill_session_tree_with_token(child_pid, Some(&run_token), false);
                    break child.wait().map_err(|source| RunnerError::Wait {
                        program: program.to_string(),
                        source,
                    })?;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(source) => {
                kill_session_tree_with_token(child_pid, Some(&run_token), false);
                let _ = child.wait();
                return Err(RunnerError::Wait {
                    program: program.to_string(),
                    source,
                });
            }
        }
    };

    let (stdout, mut formal_evidence) = if timed_out {
        out_rx
            .recv_timeout(Duration::from_millis(250))
            .unwrap_or_default()
    } else {
        let rem = timeout.saturating_sub(start.elapsed());
        match out_rx.recv_timeout(rem) {
            Ok(s) => s,
            Err(_) => {
                timed_out = true;
                kill_session_tree_with_token(child_pid, Some(&run_token), true);
                out_rx
                    .recv_timeout(Duration::from_millis(250))
                    .unwrap_or_default()
            }
        }
    };

    let (stderr, err_formal_evidence) = if timed_out {
        err_rx
            .recv_timeout(Duration::from_millis(250))
            .unwrap_or_default()
    } else {
        let rem = timeout.saturating_sub(start.elapsed());
        match err_rx.recv_timeout(rem) {
            Ok(s) => s,
            Err(_) => {
                timed_out = true;
                kill_session_tree_with_token(child_pid, Some(&run_token), true);
                err_rx
                    .recv_timeout(Duration::from_millis(250))
                    .unwrap_or_default()
            }
        }
    };
    formal_evidence.merge_from(err_formal_evidence);

    // Unconditionally reap any detached `setsid()` descendant that closed its pipes and outlived `child`.
    kill_session_tree_with_token(child_pid, Some(&run_token), true);

    let exit_code = if timed_out {
        -9
    } else {
        status.code().unwrap_or(-1)
    };

    Ok(CommandOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
        elapsed_ms: start.elapsed().as_millis() as u64,
        formal_evidence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_kills_process_group_and_setpgrp_grandchildren_cleanly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pid_file = tmp.path().join("grandchild.pid");
        let py_script = format!(
            "import os, pathlib, subprocess, time; \
             p = subprocess.Popen(['python3', '-c', 'import time; time.sleep(60)'], preexec_fn=os.setpgrp); \
             pathlib.Path({:?}).write_text(str(p.pid)); \
             time.sleep(60)",
            pid_file.display().to_string()
        );
        let out = run_command(
            "python3",
            &["-c".into(), py_script],
            None,
            Duration::from_millis(250),
        )
        .expect("spawn python3");
        assert!(out.timed_out);
        assert_eq!(out.exit_code, -9);
        assert!(
            out.elapsed_ms < 3000,
            "pipe drain hung: {}ms",
            out.elapsed_ms
        );

        let gpid: libc::pid_t = fs::read_to_string(&pid_file)
            .expect("grandchild pid file written")
            .trim()
            .parse()
            .unwrap();
        let mut dead = false;
        for _ in 0..40 {
            let alive = unsafe { libc::kill(gpid, 0) == 0 };
            if !alive {
                dead = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dead, "setpgrp grandchild {gpid} survived timeout reaper");
    }

    #[test]
    fn early_exit_parent_with_detached_setsid_grandchild_holding_pipe_is_bounded_and_reaped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pid_file = tmp.path().join("detached.pid");
        let inner = format!(
            "import os, pathlib, subprocess; \
             g = subprocess.Popen(['python3', '-c', 'import time; time.sleep(60)'], start_new_session=True); \
             pathlib.Path({:?}).write_text(str(g.pid))",
            pid_file.display().to_string()
        );
        let outer = format!(
            "import subprocess; \
             subprocess.run(['python3', '-c', {:?}], start_new_session=True, check=True)",
            inner
        );
        let out = run_command(
            "python3",
            &["-c".into(), outer],
            None,
            Duration::from_millis(300),
        )
        .expect("spawn early-exit tree");
        assert!(out.timed_out, "open pipe past deadline must flag timed_out");
        assert_eq!(out.exit_code, -9);
        assert!(
            out.elapsed_ms < 3000,
            "pipe drain hung: {}ms",
            out.elapsed_ms
        );

        let gpid: libc::pid_t = fs::read_to_string(&pid_file)
            .expect("detached pid file written")
            .trim()
            .parse()
            .unwrap();
        let mut dead = false;
        for _ in 0..40 {
            let alive = unsafe { libc::kill(gpid, 0) == 0 };
            if !alive {
                dead = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dead, "detached setsid grandchild {gpid} survived reaper");
    }

    #[test]
    fn closed_pipe_detached_setsid_grandchild_is_reaped_on_normal_exit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pid_file = tmp.path().join("closed_pipe_daemon.pid");
        let inner = format!(
            "import pathlib, subprocess; \
             g = subprocess.Popen(\
                 ['python3', '-c', 'import time; time.sleep(60)'], \
                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, \
                 start_new_session=True\
             ); \
             pathlib.Path({:?}).write_text(str(g.pid))",
            pid_file.display().to_string()
        );
        let out = run_command(
            "python3",
            &["-c".into(), inner],
            None,
            Duration::from_secs(5),
        )
        .expect("spawn closed-pipe daemon");
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, 0);

        let gpid: libc::pid_t = fs::read_to_string(&pid_file)
            .expect("daemon pid file written")
            .trim()
            .parse()
            .unwrap();
        let mut dead = false;
        for _ in 0..40 {
            let alive = unsafe { libc::kill(gpid, 0) == 0 };
            if !alive {
                dead = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            dead,
            "closed-pipe setsid daemon {gpid} outlived normal exit"
        );
    }

    #[test]
    fn bounded_stream_retains_head_and_tail_across_middle_truncation() {
        let payload = b"HEADER_12345__MIDDLE_DISCARDED_BYTES__TAIL_67890";
        let (s, _) = read_bounded_stream(&payload[..], 12, 10);
        assert!(s.starts_with("HEADER_12345"));
        assert!(s.ends_with("TAIL_67890"));
        assert!(s.contains("...[output truncated]..."));
    }

    #[test]
    fn bounded_stream_preserves_middle_protocol_lines() {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"@@CDC_ACT|OBL-HEAD:1|2\n");
        buf.extend_from_slice(&[b'x'; 256]);
        buf.extend_from_slice(b"\n@@CDC_VIOLATION|CDC-012|MON_MID|A|B|sink_mid|seed=7|time=99\n");
        buf.extend_from_slice(&[b'y'; 256]);
        buf.extend_from_slice(b"\n@@CDC_SIM_DONE|seed=7\n");

        let (s, _) = read_bounded_stream(&buf[..], 64, 48);
        assert!(s.contains("...[output truncated]..."));
        assert_eq!(
            s.matches("@@CDC_ACT|OBL-HEAD:1|2").count(),
            1,
            "head protocol line must not be duplicated"
        );
        assert_eq!(
            s.matches("@@CDC_VIOLATION|CDC-012|MON_MID|A|B|sink_mid|seed=7|time=99")
                .count(),
            1,
            "middle protocol line must be preserved across truncation"
        );
        assert_eq!(
            s.matches("@@CDC_SIM_DONE|seed=7").count(),
            1,
            "tail protocol line must not be duplicated"
        );
        assert!(!s.contains("@@CDC_TRUNCATED|"));
    }

    #[test]
    fn bounded_stream_collects_formal_cover_and_trace_evidence_from_discarded_middle() {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"HEAD_BANNER\n");
        buf.extend_from_slice(&[b'x'; 256]);
        buf.extend_from_slice(
            b"\nReached cover statement in step 4 at cdc_formal_harness: harness.sv:18.5-18.30 (\\cdc_cov_mid)\n",
        );
        buf.extend_from_slice(b"SBY 00:00:01 [task_bmc] summary: counterexample trace [task_bmc]: task_bmc/engine_0/trace.vcd\n");
        buf.extend_from_slice(&[b'y'; 256]);
        buf.extend_from_slice(b"\nSBY 00:00:01 [task_bmc] DONE (PASS, rc=0)\n");

        let (s, ev) = read_bounded_stream(&buf[..], 48, 64);
        assert!(s.contains("...[output truncated]..."));
        assert!(!s.contains("Reached cover statement"));
        assert!(!s.contains("counterexample trace"));
        assert_eq!(ev.cover_hits, 1);
        assert!(ev.reached_labels.contains("cdc_cov_mid"));
        assert_eq!(ev.trace_paths, vec!["task_bmc/engine_0/trace.vcd"]);
    }

    #[test]
    fn bounded_stream_signals_protocol_buffer_overflow() {
        let mut huge = vec![b'h'; 64];
        huge.push(b'\n');
        for i in 0..8000 {
            huge.extend_from_slice(
                format!("@@CDC_VIOLATION|CDC-012|MON_{i}|A|B|sink_{i}|seed=1|time=1\n").as_bytes(),
            );
        }
        huge.extend_from_slice(&[b't'; 64]);
        let (s_ovf, _) = read_bounded_stream(&huge[..], 32, 32);
        assert!(s_ovf.contains("@@CDC_TRUNCATED|protocol_buffer_overflow"));
    }

    #[test]
    fn bounded_stream_emits_seam_straddling_protocol_lines_once() {
        let mut straddle = Vec::new();
        straddle.extend_from_slice(b"PRE_LINE\n");
        let head_straddle_line =
            b"@@CDC_VIOLATION|CDC-012|MON_H|clk_a|clk_b|full_sink_name_alpha|seed=1|time=10\n";
        let cut_head = straddle.len() + 48; // slices `full_sink_name_alpha` in half
        straddle.extend_from_slice(head_straddle_line);
        straddle.extend_from_slice(&[b'm'; 128]);
        straddle.push(b'\n');
        let tail_straddle_line =
            b"   @@CDC_VIOLATION|CDC-012|MON_T|clk_a|clk_b|full_sink_name_beta|seed=1|time=20\n";
        straddle.extend_from_slice(tail_straddle_line);
        let post = b"POST_END\n";
        straddle.extend_from_slice(post);
        let cut_tail = post.len() + tail_straddle_line.len() - 2; // lands inside leading spaces of `tail_straddle_line`
        let (s_strad, _) = read_bounded_stream(&straddle[..], cut_head, cut_tail);
        assert_eq!(
            s_strad.matches("@@CDC_VIOLATION|").count(),
            2,
            "straddling protocol lines must appear once each without partial or duplicate records:\n{s_strad}"
        );
        assert!(s_strad.contains("MON_H|clk_a|clk_b|full_sink_name_alpha|seed=1|time=10"));
        assert!(s_strad.contains("MON_T|clk_a|clk_b|full_sink_name_beta|seed=1|time=20"));
    }

    #[test]
    fn vcd_has_timestamps_handles_binary_comments_and_non_regular_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let vcd = tmp.path().join("non_utf8.vcd");
        let mut raw_vcd = b"$comment \xff\xfe binary comment $end\n$var wire 1 ! clk $end\n$enddefinitions $end\n#0\n0!\n".to_vec();
        fs::write(&vcd, &raw_vcd).unwrap();
        assert!(vcd_has_timestamps(&vcd));
        raw_vcd.truncate(60);
        fs::write(&vcd, &raw_vcd).unwrap();
        assert!(!vcd_has_timestamps(&vcd));

        let fifo_p = tmp.path().join("witness.fifo");
        let c_fifo = std::ffi::CString::new(fifo_p.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(
            !vcd_has_timestamps(&fifo_p),
            "FIFO at VCD path must fail closed immediately without blocking"
        );
    }

    #[test]
    fn kill_session_tree_ignores_protected_and_unrelated_session_leaders() {
        let self_pid = std::process::id() as libc::pid_t;
        let self_pgrp = unsafe { libc::getpgrp() };
        let self_sid = unsafe { libc::getsid(0) };
        for bad in [-1, 0, 1, self_pid, self_pgrp, self_sid] {
            kill_session_tree(bad);
        }

        // Unrelated same-UID session leader (`sid == gpid`, `ppid != self_pid`) must NOT be killed
        // by tokenless `kill_session_tree(gpid)`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let leader_pid_f = tmp.path().join("unrelated_leader.pid");
        let spawn_status = std::process::Command::new("python3")
            .args([
                "-c",
                &format!(
                    "import pathlib, subprocess; \
                     p = subprocess.Popen(\
                         ['python3', '-c', 'import time; time.sleep(30)'], \
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, \
                         start_new_session=True\
                     ); \
                     pathlib.Path({:?}).write_text(str(p.pid))",
                    leader_pid_f.display().to_string()
                ),
            ])
            .status()
            .expect("spawn unrelated session leader");
        assert!(spawn_status.success());
        let upid: libc::pid_t = fs::read_to_string(&leader_pid_f)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        kill_session_tree(upid);
        let still_alive = unsafe { libc::kill(upid, 0) == 0 };
        unsafe {
            let _ = libc::kill(upid, libc::SIGKILL);
        }
        assert!(
            still_alive,
            "tokenless kill_session_tree killed unrelated same-UID session leader {upid}"
        );
    }
}
