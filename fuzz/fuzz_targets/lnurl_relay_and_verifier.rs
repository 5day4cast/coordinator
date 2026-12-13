#![no_main]

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::pin;
use std::task::{Context, RawWaker, RawWakerVTable, Waker};

use coordinator_escrow::lnurl_relay::{
    is_public_ip, read_control, validate_addresses, validate_dns_host, RelayRequest, RelayResponse,
};
use coordinator_escrow_verifier::lnurl_transport::validate_address;
use libfuzzer_sys::fuzz_target;

fn poll_once<F: Future>(fut: F) -> Option<F::Output> {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    match fut.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(out) => Some(out),
        std::task::Poll::Pending => None,
    }
}

fuzz_target!(|data: &[u8]| {
    // 1. Control frame reader (length-prefixed JSON) for both directions.
    let mut cursor = data;
    let _ = poll_once(read_control::<_, RelayRequest>(&mut cursor));
    let mut cursor = data;
    let _ = poll_once(read_control::<_, RelayResponse>(&mut cursor));

    // 2. Direct JSON deserialization (with deny_unknown_fields).
    let _ = serde_json::from_slice::<RelayRequest>(data);
    let _ = serde_json::from_slice::<RelayResponse>(data);

    // 3. DNS hostname and Lightning Address validation/canonicalization.
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = validate_dns_host(text);
        let _ = validate_address(text);
        if let Ok(addr) = text.parse::<SocketAddr>() {
            let _ = validate_addresses(&[addr], addr.port());
        }
    }

    // 4. Raw IPv4 / IPv6 SSRF classification and address list checks.
    if data.len() >= 6 {
        let port = u16::from_be_bytes([data[0], data[1]]);
        let v4 = IpAddr::V4(Ipv4Addr::new(data[2], data[3], data[4], data[5]));
        let _ = is_public_ip(v4);
        let mut addrs = vec![SocketAddr::new(v4, port)];
        if data.len() >= 22 {
            let mut v6_bytes = [0u8; 16];
            v6_bytes.copy_from_slice(&data[6..22]);
            let v6 = IpAddr::V6(Ipv6Addr::from(v6_bytes));
            let _ = is_public_ip(v6);
            addrs.push(SocketAddr::new(v6, port));
        }
        let _ = validate_addresses(&addrs, port);
    }
});
