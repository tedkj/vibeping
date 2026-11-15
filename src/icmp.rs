//! Windows' ICMP API, asynchronously: no admin rights, no raw socket, one thread for 100 hosts.
//! `IcmpSendEcho2` / `Icmp6SendEcho2` are called with an APC routine; the engine's thread waits
//! alertably, the completions run on it, and their buffers are parsed with `IcmpParseReplies` /
//! `Icmp6ParseReplies`. The round trip is QPC (`Instant`) from the call to the completion: the
//! API's own `RoundTripTime` is whole milliseconds, useless on a LAN; ours includes the APC's
//! delivery delay (tens of microseconds).
//!
//! The unsafe part is small: a fixed slab of reply buffers (one per request out, at most
//! `MAX_IN_FLIGHT`), each freed only after its completion ran; the APC routine only records which
//! slot finished and when. Nothing is parsed or freed inside the APC.

use crate::board::{Done, MAX_IN_FLIGHT, PAYLOAD, Prober, Tag, Waker};
use crate::hosts::Target;
use crate::stats::Loss;
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::Foundation::{ERROR_HOST_UNREACHABLE, ERROR_IO_PENDING, ERROR_NETWORK_UNREACHABLE, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::NetworkManagement::IpHelper::*;
use windows_sys::Win32::Networking::WinSock::{AF_INET6, SOCKADDR_IN6};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

pub const SUCCESS: u32 = IP_SUCCESS;
pub const TIMED_OUT: u32 = IP_REQ_TIMED_OUT;
pub const GENERAL_FAILURE: u32 = IP_GENERAL_FAILURE;
/// No slot free for the request: it never went out (the board sends it later, R-PING-1).
pub const NO_RESOURCES: u32 = IP_NO_RESOURCES;
/// Marks a local failure's status as the Win32 error a family's ICMP handle could not be made
/// with (not an IP status): `NO_HANDLE | error` (R-PING-5).
pub const NO_HANDLE: u32 = 1 << 31;

/// A status in plain words (tiles, the log, the export).
pub fn words(status: u32, ipv6: bool) -> String {
    if status & NO_HANDLE != 0 {
        return no_handle(status & !NO_HANDLE, ipv6);
    }
    let w = match status {
        IP_SUCCESS => "reply",
        IP_REQ_TIMED_OUT => "no reply in time",
        IP_TTL_EXPIRED_TRANSIT | IP_TIME_EXCEEDED => "time exceeded on the way",
        IP_TTL_EXPIRED_REASSEM => "time exceeded while reassembling",
        IP_DEST_NET_UNREACHABLE => "network unreachable",
        IP_DEST_HOST_UNREACHABLE => "host unreachable",
        IP_DEST_PROT_UNREACHABLE => "prohibited by a filter",
        IP_DEST_PORT_UNREACHABLE => "port unreachable",
        IP_DEST_UNREACHABLE => "destination unreachable",
        IP_DEST_SCOPE_MISMATCH => "the address is out of scope",
        IP_PACKET_TOO_BIG => "packet too big for the path",
        IP_SOURCE_QUENCH => "source quench",
        IP_PARAM_PROBLEM => "parameter problem",
        IP_BAD_DESTINATION => "not an address that can be pinged",
        IP_BAD_ROUTE => "bad route",
        IP_NO_RESOURCES => "out of network resources on this computer",
        IP_HW_ERROR => "a network hardware error on this computer",
        IP_BUF_TOO_SMALL => "the reply did not fit",
        IP_GENERAL_FAILURE if ipv6 => "this computer has no IPv6 route to it",
        IP_GENERAL_FAILURE => "Windows could not send the probe (general failure: is the network adapter on?)",
        IP_BAD_HEADER => "parameter problem (bad header)",
        IP_UNRECOGNIZED_NEXT_HEADER => "parameter problem (unrecognized next header)",
        IP_ICMP_ERROR => "an ICMP error",
        ERROR_NETWORK_UNREACHABLE | ERROR_HOST_UNREACHABLE if ipv6 => "this computer has no IPv6 route to it",
        ERROR_NETWORK_UNREACHABLE => "this computer has no route to that network",
        ERROR_HOST_UNREACHABLE => "this computer has no route to that host",
        s => return format!("an unexpected ICMP status ({s})"),
    };
    w.to_string()
}

/// Why probing cannot start: Windows' ICMP handle could not be made (a Win32 error, not an IP
/// status: never "an unexpected ICMP status").
pub fn no_handle(error: u32, ipv6: bool) -> String {
    format!("Windows' ICMP{} service could not be opened (error {error})", if ipv6 { "v6" } else { "" })
}

/// A loss in words: "no reply in time", "host unreachable from 10.0.0.1".
pub fn loss_words(l: &Loss, ipv6: bool) -> String {
    match l {
        Loss::Timeout => "no reply in time".into(),
        Loss::Unreachable { status, from } | Loss::Error { status, from } => format!("{} from {from}", words(*status, ipv6)),
        Loss::Local(s) => words(*s, ipv6),
        Loss::Stranger { from } => format!("answered by {from}, not by the host"),
    }
}

/// What a probe's end says. `from` is the replying address when the reply struct was filled in,
/// `target` the address the probe went to. An echo reply counts only from the target: from any
/// other address, or with no sender at all, it is a host loss that names who answered (SNB5, the same rule as VibeTrace's
/// `icmp::sent_outcome`). Windows itself matches a reply to its request (identifier, sequence).
pub fn result(status: u32, from: Option<IpAddr>, target: IpAddr, rtt_us: u32) -> Result<u32, Loss> {
    let from = from.filter(|a| !a.is_unspecified());
    match (status, from) {
        (IP_SUCCESS, Some(from)) if from == target => Ok(rtt_us),
        (IP_SUCCESS, Some(from)) => Err(Loss::Stranger { from }),
        // An echo with no sender (0.0.0.0 or ::) is not the target's either: the host's loss,
        // never "it cannot leave this computer" (rev-apply-B APB4).
        (IP_SUCCESS, None) => Err(Loss::Stranger { from: if target.is_ipv6() { Ipv6Addr::UNSPECIFIED.into() } else { Ipv4Addr::UNSPECIFIED.into() } }),
        (IP_REQ_TIMED_OUT, _) => Err(Loss::Timeout),
        (
            IP_TTL_EXPIRED_TRANSIT | IP_TIME_EXCEEDED | IP_TTL_EXPIRED_REASSEM | IP_DEST_NET_UNREACHABLE | IP_DEST_HOST_UNREACHABLE
            | IP_DEST_PROT_UNREACHABLE | IP_DEST_PORT_UNREACHABLE | IP_DEST_UNREACHABLE | IP_DEST_SCOPE_MISMATCH,
            Some(from),
        ) => Err(Loss::Unreachable { status, from }),
        (IP_PACKET_TOO_BIG | IP_SOURCE_QUENCH | IP_PARAM_PROBLEM | IP_BAD_ROUTE | IP_BAD_HEADER | IP_UNRECOGNIZED_NEXT_HEADER | IP_ICMP_ERROR, Some(from)) => {
            Err(Loss::Error { status, from })
        }
        // No sender: it never left this computer.
        (s, _) => Err(Loss::Local(s)),
    }
}

/// Windows' ICMP API.
pub struct Icmp;

impl crate::board::Network for Icmp {
    fn prober(&self, waker: Arc<Waker>) -> Result<Box<dyn Prober>, String> {
        Ok(Box::new(IcmpProber::new(waker)))
    }
}

/// Room for the reply struct, the echoed payload, an ICMP error with the quoted header, and the
/// IO_STATUS_BLOCK the asynchronous call keeps in the buffer. u64s keep it aligned.
const SLOT_WORDS: usize = 64;

struct Slot {
    busy: bool,
    tag: Tag,
    v6: bool,
    /// Where the request went: only an echo from there counts (`result`).
    to: IpAddr,
    sent: Instant,
    buf: Box<[u64; SLOT_WORDS]>,
}

/// What the APC routine gets: where to record that its slot finished.
struct Ctx {
    finished: *mut Vec<(usize, Instant)>,
    index: usize,
}

pub struct IcmpProber {
    h4: HANDLE,
    h6: HANDLE,
    waker: Arc<Waker>,
    slots: Vec<Slot>,
    // Windows holds a pointer to each Ctx until its APC runs: one box each keeps that address put.
    #[allow(clippy::vec_box)]
    ctx: Vec<Box<Ctx>>,
    /// Written by the APC routine (on this thread, inside an alertable wait), read after it.
    finished: *mut Vec<(usize, Instant)>,
    free: Vec<usize>,
    busy: usize,
    payload: [u8; PAYLOAD as usize],
    opts: IP_OPTION_INFORMATION,
    /// Per family (IPv4, IPv6): the error its handle could not be made with; it is not tried
    /// again this run, its sends fail at once.
    failed: [Option<u32>; 2],
    /// Those failures not told yet (`no_handle`).
    untold: Vec<(bool, u32)>,
}

// SAFETY: the prober is created and used on the engine's thread only (APCs go to the thread that
// issued the requests); `Send` lets the thread own it.
unsafe impl Send for IcmpProber {}

/// The APC routine: runs on the engine's thread during an alertable wait, once per request.
/// It only records the slot and the moment; parsing happens after the wait.
unsafe extern "system" fn on_end(ctx: *mut c_void, _io: *mut IO_STATUS_BLOCK, _reserved: u32) {
    let at = Instant::now();
    // SAFETY: `ctx` is one of the prober's boxed `Ctx`s, alive while any request is out; the
    // vector it points to is only touched on this thread, never while borrowed elsewhere.
    unsafe {
        let c = &*(ctx as *const Ctx);
        (*c.finished).push((c.index, at));
    }
}

impl IcmpProber {
    fn new(waker: Arc<Waker>) -> IcmpProber {
        let finished = Box::into_raw(Box::new(Vec::with_capacity(MAX_IN_FLIGHT)));
        let slots = (0..MAX_IN_FLIGHT)
            .map(|_| Slot { busy: false, tag: Tag { run: 0, host: 0, seq: 0 }, v6: false, to: IpAddr::V4(Ipv4Addr::UNSPECIFIED), sent: Instant::now(), buf: Box::new([0u64; SLOT_WORDS]) })
            .collect();
        let ctx = (0..MAX_IN_FLIGHT).map(|index| Box::new(Ctx { finished, index })).collect();
        IcmpProber {
            h4: INVALID_HANDLE_VALUE,
            h6: INVALID_HANDLE_VALUE,
            waker,
            slots,
            ctx,
            finished,
            free: (0..MAX_IN_FLIGHT).rev().collect(),
            busy: 0,
            payload: std::array::from_fn(|i| b'a' + (i % 23) as u8),
            opts: IP_OPTION_INFORMATION { Ttl: 128, ..Default::default() },
            failed: [None; 2],
            untold: Vec::new(),
        }
    }

    fn handle(&mut self, v6: bool) -> Result<HANDLE, Loss> {
        if let Some(e) = self.failed[v6 as usize] {
            return Err(Loss::Local(NO_HANDLE | e));
        }
        let h = if v6 { &mut self.h6 } else { &mut self.h4 };
        if *h == INVALID_HANDLE_VALUE || h.is_null() {
            // SAFETY: no arguments; INVALID_HANDLE_VALUE on failure.
            *h = unsafe { if v6 { Icmp6CreateFile() } else { IcmpCreateFile() } };
            if *h == INVALID_HANDLE_VALUE || h.is_null() {
                *h = INVALID_HANDLE_VALUE;
                // SAFETY: no arguments.
                let e = unsafe { GetLastError() };
                self.failed[v6 as usize] = Some(e);
                self.untold.push((v6, e));
                return Err(Loss::Local(NO_HANDLE | e));
            }
        }
        Ok(*h)
    }

    /// The finished slots' results, their slots freed.
    fn collect(&mut self) -> Vec<Done> {
        // SAFETY: not inside a wait: no APC can run now, so nothing else touches the vector.
        let fin: Vec<(usize, Instant)> = unsafe { std::mem::take(&mut *self.finished) };
        let mut out = Vec::with_capacity(fin.len());
        for (i, at) in fin {
            let Some(s) = self.slots.get_mut(i) else { continue };
            if !s.busy {
                continue;
            }
            let rtt = at.saturating_duration_since(s.sent).as_micros().min(u32::MAX as u128) as u32;
            let size = (SLOT_WORDS * 8) as u32;
            let buf = s.buf.as_mut_ptr().cast::<c_void>();
            // SAFETY: the request's completion ran, so the API is done writing the buffer; it is
            // ours, aligned and `size` bytes long, and parsing puts the first reply at its start.
            // The last error is read on the line after the parse that set it (FA4).
            let (n, err, status, from) = unsafe {
                if s.v6 {
                    let n = Icmp6ParseReplies(buf, size);
                    let err = GetLastError();
                    let r = &*(buf as *const ICMPV6_ECHO_REPLY_LH);
                    (n, err, r.Status, IpAddr::V6(Ipv6Addr::from(r.Address.sin6_addr.map(u16::from_be))))
                } else {
                    let n = IcmpParseReplies(buf, size);
                    let err = GetLastError();
                    let r = &*(buf as *const ICMP_ECHO_REPLY);
                    (n, err, r.Status, IpAddr::V4(Ipv4Addr::from(r.Address.to_ne_bytes())))
                }
            };
            let status = if n > 0 || status != 0 {
                status
            } else {
                match err {
                    0 => IP_REQ_TIMED_OUT,
                    e => e,
                }
            };
            out.push(Done { tag: s.tag, result: result(status, Some(from), s.to, rtt) });
            s.busy = false;
            self.busy -= 1;
            self.free.push(i);
        }
        out
    }

    /// Wait alertably for up to `ms`: completions run their APCs here.
    fn alertable(&self, ms: u32, with_waker: bool) {
        use windows_sys::Win32::System::Threading::{SleepEx, WaitForSingleObjectEx};
        // SAFETY: plain waits; the APCs they let run only push onto `finished`.
        unsafe {
            // Without its event (it could not be made) the wait would end at once, every time:
            // a plain alertable sleep then, Stop waiting up to the next look.
            if with_waker && !self.waker.handle().is_null() {
                WaitForSingleObjectEx(self.waker.handle(), ms, 1);
            } else {
                SleepEx(ms, 1);
            }
        }
    }
}

impl Prober for IcmpProber {
    fn send(&mut self, tag: Tag, to: Target, timeout_ms: u32) -> Result<(), Loss> {
        let v6 = to.ip.is_ipv6();
        let h = self.handle(v6)?;
        let Some(i) = self.free.pop() else { return Err(Loss::Local(IP_NO_RESOURCES)) };
        let size = (SLOT_WORDS * 8) as u32;
        let s = &mut self.slots[i];
        s.buf.fill(0);
        s.tag = tag;
        s.v6 = v6;
        s.to = to.ip;
        let buf = s.buf.as_mut_ptr().cast::<c_void>();
        let ctx = (&*self.ctx[i] as *const Ctx).cast::<c_void>();
        let data = self.payload.as_ptr().cast::<c_void>();
        s.sent = Instant::now();
        // SAFETY: asynchronous calls with an APC routine: the buffer and the context stay alive and
        // untouched until the APC has run (the slot is busy until `collect` sees it). The
        // addresses, payload and options are read during the call.
        let r = unsafe {
            match to.ip {
                IpAddr::V4(a) => IcmpSendEcho2(h, std::ptr::null_mut(), Some(on_end), ctx, u32::from_ne_bytes(a.octets()), data, PAYLOAD, &self.opts, buf, size, timeout_ms),
                IpAddr::V6(a) => {
                    let mut src: SOCKADDR_IN6 = std::mem::zeroed();
                    src.sin6_family = AF_INET6;
                    let mut dst: SOCKADDR_IN6 = std::mem::zeroed();
                    dst.sin6_family = AF_INET6;
                    dst.sin6_addr.u.Byte = a.octets();
                    dst.Anonymous.sin6_scope_id = to.scope;
                    Icmp6SendEcho2(h, std::ptr::null_mut(), Some(on_end), ctx, &src, &dst, data, PAYLOAD, &self.opts, buf, size, timeout_ms)
                }
            }
        };
        // SAFETY: no arguments; read on the line after the call that set it.
        let err = if r == 0 { unsafe { GetLastError() } } else { ERROR_IO_PENDING };
        if err != ERROR_IO_PENDING {
            // Refused at once: no request is out, no APC will come.
            self.free.push(i);
            return Err(Loss::Local(err));
        }
        // A non-zero return (the synchronous form's count, not documented with an APC) stays
        // out until its APC: NT queues the APC of an I/O that completed at once too, so freeing
        // the slot now could hand a buffer the API still writes to the next request (PING-2,
        // fable-audit FA16 weighed and kept).
        s.busy = true;
        self.busy += 1;
        Ok(())
    }

    fn wait(&mut self, ms: u64) -> Vec<Done> {
        self.alertable(ms.min(u32::MAX as u64 - 1) as u32, true);
        self.collect()
    }

    fn in_flight(&self) -> usize {
        self.busy
    }

    fn drain(&mut self, ms: u64) {
        let start = Instant::now();
        while self.busy > 0 && start.elapsed().as_millis() < ms as u128 {
            self.alertable(50, false);
            self.collect();
        }
    }

    fn no_handle(&mut self) -> Vec<(bool, u32)> {
        std::mem::take(&mut self.untold)
    }
}

impl Drop for IcmpProber {
    fn drop(&mut self) {
        self.drain(0);
        // SAFETY: opened by `handle`, closed once. Closing cancels what is still out.
        unsafe {
            if self.h4 != INVALID_HANDLE_VALUE {
                IcmpCloseHandle(self.h4);
            }
            if self.h6 != INVALID_HANDLE_VALUE {
                IcmpCloseHandle(self.h6);
            }
        }
        // Cancelled requests still end with their APC: give them a moment.
        let start = Instant::now();
        while self.busy > 0 && start.elapsed().as_millis() < 500 {
            self.alertable(20, false);
            self.collect();
        }
        if self.busy > 0 {
            // A request that never ended may still write its buffer: never free memory the
            // system could write to. Leaked on purpose (never seen; bounded by the slab).
            std::mem::forget(std::mem::take(&mut self.slots));
            std::mem::forget(std::mem::take(&mut self.ctx));
            return;
        }
        // SAFETY: made by Box::into_raw in `new`; no request is out, so no APC can touch it.
        unsafe { drop(Box::from_raw(self.finished)) };
    }
}
