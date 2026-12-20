//! A synchronous, one-shot request, run off the simulation threads. No
//! configurable URL, redirects, automatic sign-in, cookie jar or retry.
#![allow(unsafe_code)]
use anyhow::{Result, ensure};
use std::{
    ffi::c_void,
    mem::size_of,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::Networking::WinHttp::*;
use zeroize::Zeroizing;

struct Handle(*mut c_void);
impl Handle {
    fn take(h: *mut c_void) -> Result<Self> {
        ensure!(!h.is_null(), "API connection unavailable");
        Ok(Self(h))
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: take checks for null. Each successful open has one owner.
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
pub(super) fn post(key: &[u8], body: &[u8]) -> Result<(u32, Vec<u8>)> {
    ensure!(
        key.len() <= 1024 && !key.is_empty() && key.iter().all(u8::is_ascii_graphic),
        "Invalid key"
    );
    ensure!(body.len() <= 1400, "Decision input limit exceeded");
    let mut headers = Zeroizing::new(Vec::<u16>::with_capacity(key.len() + 96));
    headers.extend("Content-Type: application/json\r\nAuthorization: Bearer ".encode_utf16());
    headers.extend(key.iter().map(|&byte| u16::from(byte)));
    headers.extend("\r\n".encode_utf16());
    let len = u32::try_from(body.len())?;
    let mut payload = Vec::with_capacity(4096);
    let start = Instant::now();
    // SAFETY: synchronous WinHTTP owns its handles, in reverse drop order.
    // Strings are terminated or have explicit UTF-16 lengths. Both the
    // header and input buffers outlive reception. Output sizes match storage.
    unsafe {
        let http = Handle::take(WinHttpOpen(
            wide("Crucysian Player Bots/1").as_ptr(),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            null(),
            null(),
            0,
        ))?;
        ensure!(
            WinHttpSetTimeouts(http.0, 4500, 5500, 6500, 16000) != 0,
            "Could not set timeouts"
        );
        let site = Handle::take(WinHttpConnect(
            http.0,
            wide("api.openai.com").as_ptr(),
            443,
            0,
        ))?;
        let request = Handle::take(WinHttpOpenRequest(
            site.0,
            wide("POST").as_ptr(),
            wide("/v1/responses").as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let disabled =
            WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        ensure!(
            WinHttpSetOption(
                request.0,
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&raw const disabled).cast(),
                size_of::<u32>() as u32
            ) != 0,
            "Could not restrict request"
        );
        ensure!(
            WinHttpSendRequest(
                request.0,
                headers.as_ptr(),
                headers.len() as u32,
                body.as_ptr().cast(),
                len,
                len,
                0
            ) != 0,
            "Could not send decision"
        );
        ensure!(
            WinHttpReceiveResponse(request.0, null_mut()) != 0,
            "No response"
        );
        let mut status = 0u32;
        let mut bytes = size_of::<u32>() as u32;
        ensure!(
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &mut bytes,
                null_mut()
            ) != 0,
            "Unknown response status"
        );
        if status != 200 {
            return Ok((status, vec![]));
        }
        let mut chunk = [0u8; 4096];
        loop {
            ensure!(
                start.elapsed() < Duration::from_secs(45),
                "Response timeout"
            );
            let mut got = 0;
            ensure!(
                WinHttpReadData(
                    request.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut got
                ) != 0,
                "API read failed"
            );
            if got == 0 {
                break;
            }
            ensure!(payload.len() + got as usize <= 65536, "Response too large");
            payload.extend_from_slice(&chunk[..got as usize]);
        }
        Ok((status, payload))
    }
}
