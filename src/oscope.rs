//! RIGOL MHO98 oscilloscope over LAN (SCPI on the raw socket, TCP port 5555).
//!
//! Unlike the GPIB instruments, the oscilloscope is reached over the network:
//! this module keeps one TCP connection to it and runs in its own thread, so it
//! never blocks the GPIB bus.
//!
//! * While a browser has /osc open, the thread captures the displayed channels
//!   in a loop (`:WAV:SOUR CHANn` + `:WAV:DATA?`, NORMal mode = the 1000 screen
//!   points, WORD format) and pushes each trace as a binary WebSocket frame.
//! * Page requests (`req`) are executed between frames: allowed commands and
//!   queries only (`validate_item`), replies go back as JSON.
//!
//! Binary frame (little-endian), one per channel:
//!   0 'W', 1 source (1-4 = CH1-4, 5-8 = MATH1-4), 2..4 point count u16, 4..8 frame number u32,
//!   8 xinc f32, 12 xorigin f32, 16 yinc f32, 20 yorigin f32, 24 yref f32,
//!   28.. points u16 (raw).   volts = (raw - yorigin - yref) * yinc,
//!   time = xorigin + i * xinc  (MHO98 programming guide 3.28).

use log::{info, warn};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// Default SCPI raw-socket port of RIGOL instruments (`:LAN:VISA? SOCKet`).
pub const DEFAULT_PORT: u16 = 5555;
/// Connect / reply timeout.
const IO_TIMEOUT: Duration = Duration::from_millis(3000);
/// Wait this long after a failed connect before trying again.
const RETRY_AFTER: Duration = Duration::from_millis(3000);
/// Close the connection after this long without viewers or requests.
const IDLE_CLOSE: Duration = Duration::from_secs(30);
/// The instrument counts as quiet (no stale replies) after this long without data.
const DRAIN_QUIET: Duration = Duration::from_millis(250);
/// Re-read the waveform preamble of each channel this often (front-panel changes).
const PRE_REFRESH: Duration = Duration::from_millis(1500);
/// Largest accepted binary block (NORMal mode: 1000 points x 2 bytes).
const MAX_BLOCK: usize = 64 * 1024;
/// Header of a binary trace frame.
const FRAME_HDR: usize = 28;

// ─── Allowed commands (MHO98 programming guide, chapter 3) ──────────────────

#[derive(Clone, Copy)]
enum Arg {
    Bare,
    Num,
    Kw(&'static [&'static str]),
}

const ONOFF: &[&str] = &["ON", "OFF", "1", "0"];
const CHANS: &[&str] = &["CHAN1", "CHAN2", "CHAN3", "CHAN4"];
const PROBES: &[&str] = &[
    "0.001", "0.002", "0.005", "0.01", "0.02", "0.05", "0.1", "0.2", "0.5", "1", "2", "5",
    "10", "15", "20", "50", "100", "150", "200", "500", "1000", "1500", "2000", "5000",
    "10000", "15000", "20000", "50000",
];
const AVERAGES: &[&str] = &[
    "2", "4", "8", "16", "32", "64", "128", "256", "512", "1024", "2048", "4096", "8192",
    "16384", "32768", "65536",
];
const MSRCS: &[&str] = &["CHAN1", "CHAN2", "CHAN3", "CHAN4", "MATH1", "MATH2", "MATH3"];
/// Math operators the page offers (logic operations and A×B+C are set on the instrument).
const MOPS: &[&str] = &[
    "ADD", "SUBT", "MULT", "DIV", "FFT", "INTG", "DIFF", "SQRT", "LG", "LN", "EXP", "ABS",
    "LPAS", "HPAS", "BPAS", "BST",
];
const GEN_WAVES: &[&str] = &[
    "SIN", "SQU", "RAMP", "NOIS", "DC", "ARB", "EXPR", "EXPF", "ECG1", "GAUS", "LOR", "HAV", "SINC",
];
const MOD_WAVES: &[&str] = &["SIN", "SQU", "TRI", "UPR", "DNR", "NOIS"];
const MDEPTHS: &[&str] = &[
    "AUTO", "1k", "10k", "100k", "1M", "10M", "25M", "50M", "100M", "125M", "200M", "250M", "500M",
];

/// Commands the /osc page may send. `<n>` stands for a channel number 1-4.
const CMDS: &[(&str, Arg)] = &[
    (":RUN", Arg::Bare),
    (":STOP", Arg::Bare),
    (":SING", Arg::Bare),
    (":TFOR", Arg::Bare),
    (":AUT", Arg::Bare),
    (":CLE", Arg::Bare),
    ("*CLS", Arg::Bare),
    (":CHAN<n>:DISP", Arg::Kw(ONOFF)),
    (":CHAN<n>:SCAL", Arg::Num),
    (":CHAN<n>:OFFS", Arg::Num),
    (":CHAN<n>:COUP", Arg::Kw(&["AC", "DC", "GND"])),
    (":CHAN<n>:BWL", Arg::Kw(&["OFF", "20M", "250M"])),
    (":CHAN<n>:PROB", Arg::Kw(PROBES)),
    (":CHAN<n>:INV", Arg::Kw(ONOFF)),
    (":CHAN<n>:IMP", Arg::Kw(&["OMEG", "FIFT"])),
    (":TIM:MAIN:SCAL", Arg::Num),
    (":TIM:MAIN:OFFS", Arg::Num),
    (":TRIG:MODE", Arg::Kw(&["EDGE"])),
    (":TRIG:SWE", Arg::Kw(&["AUTO", "NORM", "SING"])),
    (":TRIG:COUP", Arg::Kw(&["AC", "DC", "LFR", "HFR"])),
    (":TRIG:EDGE:SOUR", Arg::Kw(CHANS)),
    (":TRIG:EDGE:SLOP", Arg::Kw(&["POS", "NEG", "RFAL"])),
    (":TRIG:EDGE:LEV", Arg::Num),
    (":ACQ:TYPE", Arg::Kw(&["NORM", "PEAK", "AVER", "HRES"])),
    (":ACQ:AVER", Arg::Kw(AVERAGES)),
    (":ACQ:MDEP", Arg::Kw(MDEPTHS)),
    // math (guide 3.16); <n> = MATH1-4
    (":MATH<n>:DISP", Arg::Kw(ONOFF)),
    (":MATH<n>:OPER", Arg::Kw(MOPS)),
    (":MATH<n>:SOUR1", Arg::Kw(MSRCS)),
    (":MATH<n>:SOUR2", Arg::Kw(MSRCS)),
    (":MATH<n>:SCAL", Arg::Num),
    (":MATH<n>:OFFS", Arg::Num),
    (":MATH<n>:INV", Arg::Kw(ONOFF)),
    (":MATH<n>:FFT:SOUR", Arg::Kw(MSRCS)),
    (":MATH<n>:FFT:WIND", Arg::Kw(&["RECT", "BLAC", "HANN", "HAMM", "FLAT", "TRI"])),
    (":MATH<n>:FFT:UNIT", Arg::Kw(&["VRMS", "DB"])),
    (":MATH<n>:FFT:MODE", Arg::Kw(&["NORM", "AVER", "MAXH"])),
    (":MATH<n>:FFT:AVCN", Arg::Num),
    (":MATH<n>:FFT:SCAL", Arg::Num),
    (":MATH<n>:FFT:OFFS", Arg::Num),
    (":MATH<n>:FFT:HSC", Arg::Num),
    (":MATH<n>:FFT:HCEN", Arg::Num),
    (":MATH<n>:FFT:FREQ:STAR", Arg::Num),
    (":MATH<n>:FFT:FREQ:END", Arg::Num),
    (":MATH<n>:FFT:SEAR:ENAB", Arg::Kw(ONOFF)),
    (":MATH<n>:FFT:SEAR:NUM", Arg::Num),
    (":MATH<n>:FFT:SEAR:THR", Arg::Num),
    (":MATH<n>:FFT:SEAR:EXC", Arg::Num),
    (":MATH<n>:FFT:SEAR:ORD", Arg::Kw(&["AMP", "FREQ"])),
    (":MATH<n>:FILT:W1", Arg::Num),
    (":MATH<n>:FILT:W2", Arg::Num),
    // built-in generator GEN1/GEN2 (guide 3.25); <n> = 1-2
    (":SOUR<n>:OUTP:STAT", Arg::Kw(ONOFF)),
    (":SOUR<n>:FUNC", Arg::Kw(GEN_WAVES)),
    (":SOUR<n>:FREQ", Arg::Num),
    (":SOUR<n>:PHAS", Arg::Num),
    (":SOUR<n>:FUNC:RAMP:SYMM", Arg::Num),
    (":SOUR<n>:FUNC:SQU:DUTY", Arg::Num),
    (":SOUR<n>:VOLT:AMPL", Arg::Num),
    (":SOUR<n>:VOLT:OFFS", Arg::Num),
    (":SOUR<n>:IMP", Arg::Kw(&["OMEG", "FIFT"])),
    (":SOUR<n>:MOD:STAT", Arg::Kw(ONOFF)),
    (":SOUR<n>:MOD:TYP", Arg::Kw(&["AM", "FM", "PM"])),
    (":SOUR<n>:MOD:AM:DEPT", Arg::Num),
    (":SOUR<n>:MOD:AM:INT:FREQ", Arg::Num),
    (":SOUR<n>:MOD:AM:INT:FUNC", Arg::Kw(MOD_WAVES)),
    (":SOUR<n>:MOD:FM:DEV", Arg::Num),
    (":SOUR<n>:MOD:FM:INT:FREQ", Arg::Num),
    (":SOUR<n>:MOD:FM:INT:FUNC", Arg::Kw(MOD_WAVES)),
    (":SOUR<n>:MOD:PM:DEV", Arg::Num),
    (":SOUR<n>:MOD:PM:INT:FREQ", Arg::Num),
    (":SOUR<n>:MOD:PM:INT:FUNC", Arg::Kw(MOD_WAVES)),
];

/// Read-only queries the /osc page may send.
const QUERIES: &[&str] = &[
    "*IDN?", ":TRIG:STAT?", ":SYST:ERR?", ":ACQ:SRAT?", ":ACQ:MDEP?", ":ACQ:TYPE?",
    ":ACQ:AVER?", ":ACQ:BITS?", ":TIM:MAIN:SCAL?", ":TIM:MAIN:OFFS?", ":TRIG:MODE?",
    ":TRIG:SWE?", ":TRIG:COUP?", ":TRIG:EDGE:SOUR?", ":TRIG:EDGE:SLOP?", ":TRIG:EDGE:LEV?",
    ":CHAN<n>:DISP?", ":CHAN<n>:SCAL?", ":CHAN<n>:OFFS?", ":CHAN<n>:COUP?", ":CHAN<n>:BWL?",
    ":CHAN<n>:PROB?", ":CHAN<n>:INV?", ":CHAN<n>:IMP?", ":CHAN<n>:UNIT?",
    ":MATH<n>:DISP?", ":MATH<n>:OPER?", ":MATH<n>:SOUR1?", ":MATH<n>:SOUR2?", ":MATH<n>:SCAL?",
    ":MATH<n>:OFFS?", ":MATH<n>:INV?", ":MATH<n>:FFT:SOUR?", ":MATH<n>:FFT:WIND?",
    ":MATH<n>:FFT:UNIT?", ":MATH<n>:FFT:MODE?", ":MATH<n>:FFT:AVCN?", ":MATH<n>:FFT:SCAL?",
    ":MATH<n>:FFT:OFFS?", ":MATH<n>:FFT:HSC?", ":MATH<n>:FFT:HCEN?", ":MATH<n>:FFT:FREQ:STAR?",
    ":MATH<n>:FFT:FREQ:END?", ":MATH<n>:FFT:SEAR:ENAB?", ":MATH<n>:FFT:SEAR:NUM?",
    ":MATH<n>:FFT:SEAR:THR?", ":MATH<n>:FFT:SEAR:EXC?", ":MATH<n>:FFT:SEAR:ORD?",
    ":MATH<n>:FFT:SEAR:RES?", ":MATH<n>:FILT:W1?", ":MATH<n>:FILT:W2?",
    ":SOUR<n>:OUTP:STAT?", ":SOUR<n>:FUNC?", ":SOUR<n>:FREQ?", ":SOUR<n>:PHAS?",
    ":SOUR<n>:FUNC:RAMP:SYMM?", ":SOUR<n>:FUNC:SQU:DUTY?", ":SOUR<n>:VOLT:AMPL?",
    ":SOUR<n>:VOLT:OFFS?", ":SOUR<n>:IMP?", ":SOUR<n>:MOD:STAT?", ":SOUR<n>:MOD:TYP?",
    ":SOUR<n>:MOD:AM:DEPT?", ":SOUR<n>:MOD:AM:INT:FREQ?", ":SOUR<n>:MOD:AM:INT:FUNC?",
    ":SOUR<n>:MOD:FM:DEV?", ":SOUR<n>:MOD:FM:INT:FREQ?", ":SOUR<n>:MOD:FM:INT:FUNC?",
    ":SOUR<n>:MOD:PM:DEV?", ":SOUR<n>:MOD:PM:INT:FREQ?", ":SOUR<n>:MOD:PM:INT:FUNC?",
];

/// ":CHAN3:SCAL" → ":CHAN<n>:SCAL", ":MATH2:OPER" → ":MATH<n>:OPER" (1-4),
/// ":SOUR1:FREQ" → ":SOUR<n>:FREQ" (generator 1-2); other headers unchanged.
fn generic(head: &str) -> Option<String> {
    for (pre, max) in [(":CHAN", '4'), (":MATH", '4'), (":SOUR", '2')] {
        if let Some(rest) = head.strip_prefix(pre) {
            let mut c = rest.chars();
            return match c.next() {
                Some(d) if ('1'..=max).contains(&d) && c.as_str().starts_with(':') => Some(format!("{}<n>{}", pre, c.as_str())),
                _ => None,
            };
        }
    }
    Some(head.to_string())
}

fn num_ok(a: &str) -> bool {
    !a.is_empty()
        && a.len() <= 20
        && a.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
        && a.parse::<f64>().map_or(false, |x| x.is_finite() && x.abs() < 1e10) // FFT: up to 2 GHz
}

/// Validate one request item: an allowed query, or "<HEADER> [<arg>]".
pub fn validate_item(item: &str) -> Result<(), &'static str> {
    let mut it = item.split_whitespace();
    let head = it.next().ok_or("empty command")?;
    let arg = it.next();
    if it.next().is_some() {
        return Err("too many arguments");
    }
    let g = generic(head).ok_or("invalid channel")?;
    if g.ends_with('?') {
        return if arg.is_none() && QUERIES.contains(&g.as_str()) {
            Ok(())
        } else {
            Err("query not allowed from this page")
        };
    }
    let rule = CMDS.iter().find(|(h, _)| *h == g).map(|(_, r)| *r)
        .ok_or("command not allowed from this page")?;
    let ok = match (rule, arg) {
        (Arg::Bare, None) => true,
        (Arg::Num, Some(a)) => num_ok(a),
        (Arg::Kw(kw), Some(a)) => kw.contains(&a),
        _ => false,
    };
    if ok { Ok(()) } else { Err("invalid argument for this command") }
}

// ─── SCPI connection ─────────────────────────────────────────────────────────

struct Conn {
    s: TcpStream,
    /// Received bytes not consumed yet.
    buf: Vec<u8>,
}

/// Readable error text: lwIP reports a receive timeout as EAGAIN ("No more processes").
fn err_text(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "no reply from the oscilloscope (timeout)".to_string(),
        _ => e.to_string(),
    }
}

fn io_err(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string())
}

impl Conn {
    fn open(host: &str, port: u16) -> std::io::Result<Conn> {
        let addr = (host, port).to_socket_addrs()?.next()
            .ok_or_else(|| io_err("host not found"))?;
        let s = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
        s.set_read_timeout(Some(IO_TIMEOUT))?;
        s.set_write_timeout(Some(IO_TIMEOUT))?;
        let _ = s.set_nodelay(true);
        Ok(Conn { s, buf: Vec::with_capacity(4096) })
    }

    /// Discard whatever the instrument still sends. Its output queue is shared by
    /// all connections: replies left over from an earlier (timed-out or other)
    /// client would otherwise be taken as answers to our queries.
    fn drain(&mut self) -> std::io::Result<()> {
        self.s.set_read_timeout(Some(DRAIN_QUIET))?;
        let mut tmp = [0u8; 1460];
        let t0 = Instant::now();
        let mut n_total = 0usize;
        while t0.elapsed() < Duration::from_secs(3) {
            match self.s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => n_total += n,
                Err(_) => break, // quiet for DRAIN_QUIET
            }
        }
        self.buf.clear();
        self.s.set_read_timeout(Some(IO_TIMEOUT))?;
        if n_total > 0 {
            info!("[OSC] discarded {} stale bytes", n_total);
        }
        Ok(())
    }

    /// Send one or more '\n'-terminated program messages in a single write.
    fn send(&mut self, text: &str) -> std::io::Result<()> {
        self.s.write_all(text.as_bytes())
    }

    fn more(&mut self) -> std::io::Result<()> {
        let mut tmp = [0u8; 1460];
        let n = self.s.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "connection closed"));
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(())
    }

    fn line(&mut self) -> std::io::Result<String> {
        loop {
            if let Some(p) = self.buf.iter().position(|&b| b == b'\n') {
                let l: Vec<u8> = self.buf.drain(..=p).collect();
                return Ok(String::from_utf8_lossy(&l).trim().to_string());
            }
            if self.buf.len() > 8192 {
                return Err(io_err("reply too long"));
            }
            self.more()?;
        }
    }

    fn query(&mut self, q: &str) -> std::io::Result<String> {
        self.send(&format!("{}\n", q))?;
        self.line()
    }

    /// Read an IEEE 488.2 definite-length block (#NXXXX<data>) and its terminator.
    fn block(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
        while self.buf.len() < 2 {
            self.more()?;
        }
        if self.buf[0] != b'#' || !(b'1'..=b'9').contains(&self.buf[1]) {
            return Err(io_err("not a binary block"));
        }
        let nd = (self.buf[1] - b'0') as usize;
        while self.buf.len() < 2 + nd {
            self.more()?;
        }
        let len: usize = core::str::from_utf8(&self.buf[2..2 + nd]).ok()
            .and_then(|s| s.parse().ok()).ok_or_else(|| io_err("bad block length"))?;
        if len > MAX_BLOCK {
            return Err(io_err("block too large"));
        }
        let end = 2 + nd + len;
        while self.buf.len() < end + 1 {
            self.more()?;
        }
        out.clear();
        out.extend_from_slice(&self.buf[2 + nd..end]);
        let skip = if self.buf[end] == b'\n' { end + 1 } else { end };
        self.buf.drain(..skip);
        Ok(())
    }
}

// ─── Capture state ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, Default)]
struct Pre {
    xinc: f32,
    xorg: f32,
    yinc: f32,
    yorg: f32,
    yref: f32,
}

/// Parse `:WAV:PRE?` (format,type,points,count,xinc,xorg,xref,yinc,yorg,yref).
fn parse_pre(s: &str) -> Option<Pre> {
    let v: Vec<f32> = s.split(',').map(|x| x.trim().parse().ok()).collect::<Option<_>>()?;
    if v.len() < 10 {
        return None;
    }
    Some(Pre { xinc: v[4], xorg: v[5], yinc: v[7], yorg: v[8], yref: v[9] })
}

struct Capture {
    /// Bit 0..3 = CH1..4, bit 4..7 = MATH1..4 to read (the displayed ones, told by the page).
    chans: u8,
    /// Frame-rate cap.
    fps: u8,
    pre: [Option<(Pre, Instant)>; 8],
    /// Channel currently selected with :WAV:SOUR (0 = unknown).
    src: u8,
    frame_no: u32,
    data: Vec<u8>,
}

impl Capture {
    fn new() -> Self {
        Capture { chans: 1, fps: 20, pre: [None; 8], src: 0, frame_no: 0, data: Vec::new() }
    }
    fn invalidate(&mut self) {
        self.pre = [None; 8];
        self.src = 0;
    }
}

enum Msg {
    Start { chans: u8, fps: u8 },
    Stop,
    Req(Vec<String>, String),
    Target(String, u16),
}

static TX: Mutex<Option<Sender<Msg>>> = Mutex::new(None);
static RUNNING: AtomicBool = AtomicBool::new(false);
static CONNECTED: AtomicBool = AtomicBool::new(false);

fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push(' '),
            c => o.push(c),
        }
    }
    o
}

fn state_msg(host: &str, port: u16, idn: &str) -> String {
    format!(r#"{{"type":"state","connected":{},"running":{},"host":"{}","port":{},"idn":"{}"}}"#,
            CONNECTED.load(Ordering::Relaxed), RUNNING.load(Ordering::Relaxed),
            json_escape(host), port, json_escape(idn))
}

/// Capture one frame: every requested channel, one binary message each.
fn capture(c: &mut Conn, cap: &mut Capture) -> std::io::Result<()> {
    cap.frame_no = cap.frame_no.wrapping_add(1);
    for ch in 1..=8u8 {
        if cap.chans & (1 << (ch - 1)) == 0 {
            continue;
        }
        let i = (ch - 1) as usize;
        let mut cmd = String::new();
        if cap.src != ch {
            if ch <= 4 {
                cmd.push_str(&format!(":WAV:SOUR CHAN{}\n", ch));
            } else {
                cmd.push_str(&format!(":WAV:SOUR MATH{}\n", ch - 4));
            }
            cap.src = ch;
        }
        let stale = cap.pre[i].map_or(true, |(_, t)| t.elapsed() >= PRE_REFRESH);
        if stale {
            cmd.push_str(":WAV:PRE?\n");
            c.send(&cmd)?;
            cmd.clear();
            let l = c.line()?;
            match parse_pre(&l) {
                Some(p) => cap.pre[i] = Some((p, Instant::now())),
                None => warn!("[OSC] bad preamble: {}", l),
            }
        }
        cmd.push_str(":WAV:DATA?\n");
        c.send(&cmd)?;
        let mut data = core::mem::take(&mut cap.data);
        c.block(&mut data)?;
        let p = cap.pre[i].map(|(p, _)| p).unwrap_or_default();
        let n = data.len() / 2;
        let mut f = Vec::with_capacity(FRAME_HDR + n * 2);
        f.push(b'W');
        f.push(ch);
        f.extend_from_slice(&(n as u16).to_le_bytes());
        f.extend_from_slice(&cap.frame_no.to_le_bytes());
        for x in [p.xinc, p.xorg, p.yinc, p.yorg, p.yref] {
            f.extend_from_slice(&x.to_le_bytes());
        }
        f.extend_from_slice(&data[..n * 2]);
        cap.data = data;
        crate::bridge::osc_frame(ch, f);
    }
    Ok(())
}

/// Execute page request items in order; reply {"type":"osc","id":…,"vals":{query:reply},"err":…}.
fn request(c: &mut Conn, cap: &mut Capture, items: &[String], id: &str) -> std::io::Result<()> {
    let mut vals = String::new();
    let mut wrote = false;
    let mut r = Ok(());
    for it in items {
        if it.ends_with(":SEAR:RES?") {
            // The FFT peak table spans several lines (one per peak, then an empty line):
            // read up to the reply of an *OPC? sent right after it.
            let r2 = c.send(&format!("{}\n*OPC?\n", it)).and_then(|_| {
                let mut rows: Vec<String> = Vec::new();
                for _ in 0..40 {
                    let l = c.line()?;
                    if l == "1" {
                        return Ok(rows.join(";"));
                    }
                    if !l.is_empty() {
                        rows.push(l);
                    }
                }
                Err(io_err("peak table too long"))
            });
            match r2 {
                Ok(v) => {
                    if !vals.is_empty() {
                        vals.push(',');
                    }
                    vals.push_str(&format!(r#""{}":"{}""#, json_escape(it), json_escape(&v)));
                }
                Err(e) => { r = Err(e); break; }
            }
        } else if it.ends_with('?') {
            match c.query(it) {
                Ok(v) => {
                    if !vals.is_empty() {
                        vals.push(',');
                    }
                    vals.push_str(&format!(r#""{}":"{}""#, json_escape(it), json_escape(&v)));
                }
                Err(e) => { r = Err(e); break; }
            }
        } else {
            info!("[OSC] {}", it);
            wrote = true;
            if let Err(e) = c.send(&format!("{}\n", it)) {
                r = Err(e);
                break;
            }
        }
    }
    if wrote {
        cap.invalidate(); // scale / offset / timebase may have changed
    }
    let err = match &r { Ok(_) => String::new(), Err(e) => err_text(e) };
    crate::bridge::osc_text(&format!(r#"{{"type":"osc","id":"{}","vals":{{{}}},"err":"{}"}}"#,
                                     json_escape(id), vals, json_escape(&err)));
    r
}

/// Start the oscilloscope thread. `host` may be empty (not configured yet).
pub fn start(host: &str, port: u16) {
    let (tx, rx): (Sender<Msg>, Receiver<Msg>) = mpsc::channel();
    *TX.lock().unwrap() = Some(tx);
    let host = host.trim().to_string();
    thread::Builder::new()
        .name("oscope".into())
        .stack_size(8192)
        .spawn(move || worker(rx, host, port))
        .expect("spawn oscope thread");
}

fn worker(rx: Receiver<Msg>, mut host: String, mut port: u16) {
    let mut conn: Option<Conn> = None;
    let mut cap = Capture::new();
    let mut idn = String::new();
    // Do not try to connect before this time (after a failure).
    let mut retry_at: Option<Instant> = None;
    let mut last_use = Instant::now();
    let mut next_frame = Instant::now();
    loop {
        // ── messages (wait while idle, poll while capturing) ──
        let running = RUNNING.load(Ordering::Relaxed);
        let wait = if running {
            next_frame.saturating_duration_since(Instant::now())
        } else {
            Duration::from_millis(500)
        };
        let mut msgs = Vec::new();
        match rx.recv_timeout(wait) {
            Ok(m) => msgs.push(m),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        while let Ok(m) = rx.try_recv() {
            msgs.push(m);
        }
        let mut reqs = Vec::new();
        for m in msgs {
            match m {
                Msg::Start { chans, fps } => {
                    cap.chans = chans;
                    cap.fps = fps.clamp(1, 30);
                    if !RUNNING.swap(true, Ordering::Relaxed) {
                        info!("[OSC] capture start (chans {:04b}, {} fps)", cap.chans, cap.fps);
                    }
                    retry_at = None; // a (re)started page retries at once
                    crate::bridge::osc_text(&state_msg(&host, port, &idn));
                }
                Msg::Stop => {
                    if RUNNING.swap(false, Ordering::Relaxed) {
                        info!("[OSC] capture stop");
                    }
                }
                Msg::Req(items, id) => reqs.push((items, id)),
                Msg::Target(h, p) => {
                    if h != host || p != port {
                        info!("[OSC] target {}:{}", h, p);
                        host = h;
                        port = p;
                        conn = None;
                        CONNECTED.store(false, Ordering::Relaxed);
                        idn.clear();
                        retry_at = None;
                        crate::bridge::osc_text(&state_msg(&host, port, &idn));
                    }
                }
            }
        }
        let running = RUNNING.load(Ordering::Relaxed);
        if !running && reqs.is_empty() {
            if conn.is_some() && last_use.elapsed() >= IDLE_CLOSE {
                info!("[OSC] idle — closing connection");
                conn = None;
                CONNECTED.store(false, Ordering::Relaxed);
            }
            continue;
        }
        last_use = Instant::now();

        // ── connect when needed ──
        if conn.is_none() {
            if host.is_empty() {
                for (_, id) in &reqs {
                    crate::bridge::osc_text(&format!(r#"{{"type":"osc","id":"{}","vals":{{}},"err":"oscilloscope address not set"}}"#, json_escape(id)));
                }
                next_frame = Instant::now() + RETRY_AFTER;
                continue;
            }
            if retry_at.map_or(false, |t| Instant::now() < t) {
                for (_, id) in &reqs {
                    crate::bridge::osc_text(&format!(r#"{{"type":"osc","id":"{}","vals":{{}},"err":"not connected"}}"#, json_escape(id)));
                }
                next_frame = Instant::now() + Duration::from_millis(500);
                continue;
            }
            match Conn::open(&host, port).and_then(|mut c| {
                c.drain()?;
                c.send(":WAV:MODE NORM\n:WAV:FORM WORD\n")?;
                let i = c.query("*IDN?")?;
                if i.starts_with('#') || !i.contains(',') {
                    return Err(io_err("unexpected reply to *IDN? (another SCPI client active?)"));
                }
                Ok((c, i))
            }) {
                Ok((c, i)) => {
                    info!("[OSC] connected to {}:{} — {}", host, port, i);
                    conn = Some(c);
                    idn = i;
                    cap.invalidate();
                    CONNECTED.store(true, Ordering::Relaxed);
                    retry_at = None;
                }
                Err(e) => {
                    warn!("[OSC] connect {}:{} failed: {}", host, port, e);
                    CONNECTED.store(false, Ordering::Relaxed);
                    retry_at = Some(Instant::now() + RETRY_AFTER);
                    crate::bridge::osc_error(&format!("connect {}:{}: {}", host, port, err_text(&e)));
                    for (_, id) in &reqs {
                        crate::bridge::osc_text(&format!(r#"{{"type":"osc","id":"{}","vals":{{}},"err":"not connected"}}"#, json_escape(id)));
                    }
                }
            }
            crate::bridge::osc_text(&state_msg(&host, port, &idn));
            if conn.is_none() {
                next_frame = Instant::now() + Duration::from_millis(500);
                continue;
            }
        }

        // ── requests first, then one frame ──
        let c = conn.as_mut().unwrap();
        let mut r = Ok(());
        for (items, id) in &reqs {
            r = request(c, &mut cap, items, id);
            if r.is_err() {
                break;
            }
        }
        if r.is_ok() && running && Instant::now() >= next_frame {
            let t0 = Instant::now();
            r = capture(c, &mut cap);
            next_frame = t0 + Duration::from_millis(1000 / cap.fps.max(1) as u64);
        }
        if let Err(e) = r {
            // A timeout leaves unread replies in the pipe: start a new connection.
            warn!("[OSC] I/O error: {} — reconnecting", e);
            crate::bridge::osc_error(&err_text(&e));
            conn = None;
            CONNECTED.store(false, Ordering::Relaxed);
            retry_at = Some(Instant::now() + Duration::from_millis(500));
            crate::bridge::osc_text(&state_msg(&host, port, &idn));
        }
    }
}

fn send(m: Msg) {
    if let Some(tx) = TX.lock().unwrap().as_ref() {
        let _ = tx.send(m);
    }
}

/// Start (or update) the capture loop: `chans` = bit mask (bit 0-3 CH1-4, bit 4-7 MATH1-4).
pub fn capture_start(chans: u8, fps: u8) {
    send(Msg::Start { chans, fps });
}

pub fn capture_stop() {
    send(Msg::Stop);
}

/// Queue a page request (validated here).
pub fn request_queue(items: &[&str], id: &str) -> Result<(), &'static str> {
    if items.is_empty() || items.len() > 32 {
        return Err("1-32 items per request");
    }
    for it in items {
        validate_item(it)?;
    }
    let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(16).collect();
    send(Msg::Req(items.iter().map(|s| s.to_string()).collect(), id));
    Ok(())
}

/// Change the oscilloscope address (takes effect at once).
pub fn set_target(host: &str, port: u16) {
    send(Msg::Target(host.trim().to_string(), port));
}

pub fn running() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

pub fn connected() -> bool {
    CONNECTED.load(Ordering::Relaxed)
}

/// Host name / IPv4 address check for the configuration (no spaces or quotes).
pub fn host_ok(h: &str) -> bool {
    let h = h.trim();
    h.is_empty()
        || (h.len() <= 63 && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
}
