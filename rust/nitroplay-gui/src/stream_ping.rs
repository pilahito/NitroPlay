//! Optional IPv4 ICMP echo ping for the connected console, not stream latency.
use std::net::Ipv4Addr;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(4);
const CHECK_STOP: Duration = Duration::from_millis(100);
const TIMEOUT_MS: u32 = 700;

pub struct PingProbe(Arc<AtomicU32>);

impl PingProbe {
    pub fn start(host: &str, stop: Arc<AtomicBool>) -> Self {
        let latest = Arc::new(AtomicU32::new(0));
        if let Some(ip) = console_ipv4(host) {
            let value = Arc::clone(&latest);
            let _ = std::thread::Builder::new().name("nitroplay-icmp".into()).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let started = Instant::now();
                    let ms = win_icmp::echo(ip, TIMEOUT_MS);
                    // Zero denotes no reply; a genuine 0 ms echo is encoded as one.
                    value.store(ms.map_or(0, |time| time.saturating_add(1)), Ordering::Relaxed);
                    while !stop.load(Ordering::Relaxed) {
                        let left = INTERVAL.saturating_sub(started.elapsed());
                        if left.is_zero() {
                            break;
                        }
                        std::thread::sleep(left.min(CHECK_STOP));
                    }
                }
            });
        }
        Self(latest)
    }

    pub fn last_ms(&self) -> Option<u32> {
        self.0.load(Ordering::Relaxed).checked_sub(1)
    }
}

fn console_ipv4(host: &str) -> Option<Ipv4Addr> {
    let ip: Ipv4Addr = host.parse().ok()?;
    (!ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() && !ip.is_loopback()).then_some(ip)
}

fn successful_echo(expected: u32, actual: u32, status: u32, round_trip: u32) -> Option<u32> {
    (actual == expected && status == 0).then_some(round_trip)
}

#[cfg(windows)]
mod win_icmp {
    use super::{successful_echo, Ipv4Addr};
    use std::{ffi::c_void, ptr};

    #[link(name = "iphlpapi")]
    extern "system" {
        fn IcmpCreateFile() -> *mut c_void;
        fn IcmpCloseHandle(handle: *mut c_void) -> i32;
        fn IcmpSendEcho(
            handle: *mut c_void,
            destination: u32,
            request: *const c_void,
            request_size: u16,
            options: *const c_void,
            reply: *mut c_void,
            reply_size: u32,
            timeout: u32,
        ) -> u32;
    }

    pub(super) fn echo(ip: Ipv4Addr, timeout: u32) -> Option<u32> {
        let destination = u32::from_ne_bytes(ip.octets());
        let request = [0u8; 8];
        // Aligned storage for an ICMP_ECHO_REPLY plus data and ICMP error overhead.
        // On 32/64-bit Windows the first three native u32 fields are Address, Status and RoundTripTime.
        let mut reply = [0u64; 32];
        unsafe {
            let handle = IcmpCreateFile();
            if handle.is_null() || handle as isize == -1 {
                return None;
            }
            let count = IcmpSendEcho(
                handle, destination, request.as_ptr().cast(), request.len() as u16,
                ptr::null(), reply.as_mut_ptr().cast(), std::mem::size_of_val(&reply) as u32, timeout,
            );
            IcmpCloseHandle(handle);
            if count == 0 {
                return None;
            }
            let fields = reply.as_ptr().cast::<u32>();
            successful_echo(destination, *fields, *fields.add(1), *fields.add(2))
        }
    }
}

#[cfg(not(windows))]
mod win_icmp {
    pub(super) fn echo(_: super::Ipv4Addr, _: u32) -> Option<u32> { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_literal_unicast_console_ipv4_is_allowed() {
        assert_eq!(console_ipv4("192.0.2.1"), Some(Ipv4Addr::new(192, 0, 2, 1)));
        for host in ["localhost", "ps5.example.test", "::1", "127.0.0.1", "0.0.0.0", "224.1.1.1", "255.255.255.255", "192.0.2.1:9295"] {
            assert_eq!(console_ipv4(host), None, "{host}");
        }
    }

    #[test]
    fn only_a_successful_reply_from_the_configured_address_is_used() {
        assert_eq!(successful_echo(42, 42, 0, 0), Some(0));
        assert_eq!(successful_echo(42, 42, 0, 13), Some(13));
        assert_eq!(successful_echo(42, 43, 0, 1), None);
        assert_eq!(successful_echo(42, 42, 11010, 4), None);
        assert_eq!(PingProbe(Arc::new(AtomicU32::new(0))).last_ms(), None);
        assert_eq!(PingProbe(Arc::new(AtomicU32::new(1))).last_ms(), Some(0));
    }
}