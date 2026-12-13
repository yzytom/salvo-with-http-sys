use std::collections::HashSet;
use std::io;
use std::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use http::header::{CONTENT_LENGTH, HeaderName, HeaderValue};
use http::{Method, StatusCode, Version};
use http_body_util::BodyExt;
use salvo::conn::SocketAddr;
use salvo::http::body::ReqBody;
use salvo::{ConnCtrl, Request, Service};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_CONNECTION_INVALID, ERROR_HANDLE_EOF, ERROR_MORE_DATA,
    ERROR_OPERATION_ABORTED, ERROR_SUCCESS, HANDLE,
};
use windows_sys::Win32::Networking::HttpServer::*;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
};

const API_VERSION: HTTPAPI_VERSION = HTTPAPI_VERSION {
    HttpApiMajorVersion: 2,
    HttpApiMinorVersion: 0,
};
const MAX_BODY_SIZE: usize = 64 * 1024;
const REQUEST_HEADERS: [&str; 41] = [
    "cache-control",
    "connection",
    "date",
    "keep-alive",
    "pragma",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
    "warning",
    "allow",
    "content-length",
    "content-type",
    "content-encoding",
    "content-language",
    "content-location",
    "content-md5",
    "content-range",
    "expires",
    "last-modified",
    "accept",
    "accept-charset",
    "accept-encoding",
    "accept-language",
    "authorization",
    "cookie",
    "expect",
    "from",
    "host",
    "if-match",
    "if-modified-since",
    "if-none-match",
    "if-range",
    "if-unmodified-since",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "range",
    "te",
    "translate",
    "user-agent",
];

struct HttpApi;

impl Drop for HttpApi {
    fn drop(&mut self) {
        unsafe { HttpTerminate(HTTP_INITIALIZE_SERVER, null_mut()) };
    }
}

struct QueueState {
    stopping: bool,
    active: HashSet<u64>,
}

struct RequestQueue {
    handle: HANDLE,
    session: u64,
    group: u64,
    state: Mutex<QueueState>,
    _api: HttpApi,
}

// HTTP.sys 允许多个线程并发访问同一请求队列；Arc 保证所有调用结束后才关闭句柄。
unsafe impl Send for RequestQueue {}
unsafe impl Sync for RequestQueue {}

impl RequestQueue {
    fn bind(prefix: &str) -> io::Result<Self> {
        if !(prefix.starts_with("http://") || prefix.starts_with("https://"))
            || !prefix.ends_with('/')
            || prefix.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "URL 前缀必须以 http:// 或 https:// 开头、以 / 结尾，且不能包含空字符",
            ));
        }
        check(unsafe { HttpInitialize(API_VERSION, HTTP_INITIALIZE_SERVER, null_mut()) })?;
        let mut queue = Self {
            handle: null_mut(),
            session: 0,
            group: 0,
            state: Mutex::new(QueueState {
                stopping: false,
                active: HashSet::new(),
            }),
            _api: HttpApi,
        };
        unsafe {
            check(HttpCreateServerSession(API_VERSION, &mut queue.session, 0))?;
            check(HttpCreateUrlGroup(queue.session, &mut queue.group, 0))?;
            check(HttpCreateRequestQueue(
                API_VERSION,
                null(),
                null(),
                0,
                &mut queue.handle,
            ))?;
            let binding = HTTP_BINDING_INFO {
                Flags: HTTP_PROPERTY_FLAGS { _bitfield: 1 },
                RequestQueueHandle: queue.handle,
            };
            check(HttpSetUrlGroupProperty(
                queue.group,
                HttpServerBindingProperty,
                (&binding as *const HTTP_BINDING_INFO).cast(),
                size_of::<HTTP_BINDING_INFO>() as u32,
            ))?;
            let wide_prefix: Vec<u16> = prefix.encode_utf16().chain(Some(0)).collect();
            let result = HttpAddUrlToUrlGroup(queue.group, wide_prefix.as_ptr(), 0, 0);
            if result == ERROR_ACCESS_DENIED {
                let user = format!(
                    "{}\\{}",
                    std::env::var("USERDOMAIN").unwrap_or_default(),
                    std::env::var("USERNAME").unwrap_or_default(),
                );
                eprintln!(
                    "HTTP.sys URL 注册被拒绝。请在管理员 PowerShell 中运行一次：\n\
                     netsh http add urlacl url={prefix} user=\"{user}\"\n\
                     然后以普通用户重新启动程序。"
                );
            }
            check(result)?;
        }
        Ok(queue)
    }

    fn shutdown(&self) -> io::Result<()> {
        let requests = {
            let mut state = self.state.lock().expect("请求队列状态锁中毒");
            state.stopping = true;
            state.active.iter().copied().collect::<Vec<_>>()
        };
        // 队列关闭不会唤醒所有同步请求体读取，先取消活动请求以关闭其连接。
        for request_id in requests {
            unsafe { HttpCancelHttpRequest(self.handle, request_id, null_mut()) };
        }
        check(unsafe { HttpShutdownRequestQueue(self.handle) })
    }

    fn receive(&self, buffer: &mut Vec<u64>) -> io::Result<bool> {
        let mut request_id = 0;
        loop {
            let mut required = 0;
            let result = unsafe {
                HttpReceiveHttpRequest(
                    self.handle,
                    request_id,
                    0,
                    buffer.as_mut_ptr().cast(),
                    (buffer.len() * size_of::<u64>()) as u32,
                    &mut required,
                    null_mut(),
                )
            };
            match result {
                ERROR_SUCCESS => return Ok(true),
                ERROR_MORE_DATA => {
                    // HTTP_REQUEST 含有 64 位字段，缓冲区必须满足其对齐要求。
                    request_id =
                        unsafe { (*buffer.as_ptr().cast::<HTTP_REQUEST_V2>()).Base.RequestId };
                    buffer.resize((required as usize).div_ceil(size_of::<u64>()), 0);
                }
                ERROR_CONNECTION_INVALID => request_id = 0,
                ERROR_OPERATION_ABORTED => return Ok(false),
                _ => return Err(io::Error::from_raw_os_error(result as i32)),
            }
        }
    }

    fn read_body(&self, request: &HTTP_REQUEST_V1) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        if request.Flags & HTTP_REQUEST_FLAG_MORE_ENTITY_BODY_EXISTS == 0 {
            return Ok(body);
        }
        let mut buffer = [0_u8; 8192];
        loop {
            let mut received = 0;
            let result = unsafe {
                HttpReceiveRequestEntityBody(
                    self.handle,
                    request.RequestId,
                    0,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut received,
                    null_mut(),
                )
            };
            if result == ERROR_HANDLE_EOF {
                return Ok(body);
            }
            check(result)?;
            if body.len() + received as usize > MAX_BODY_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "请求体不能超过 64 KiB",
                ));
            }
            body.extend_from_slice(&buffer[..received as usize]);
        }
    }

    fn send(
        &self,
        request_id: u64,
        status: StatusCode,
        headers: &http::HeaderMap,
        body: &[u8],
        disconnect: bool,
    ) -> io::Result<()> {
        let reason = status.canonical_reason().unwrap_or("");
        let mut response = HTTP_RESPONSE_V2::default();
        response.Base.Version = HTTP_VERSION {
            MajorVersion: 1,
            MinorVersion: 1,
        };
        response.Base.StatusCode = status.as_u16();
        response.Base.pReason = reason.as_ptr();
        response.Base.ReasonLength = reason.len() as u16;

        let mut known: [Vec<HTTP_KNOWN_HEADER>; 20] = std::array::from_fn(|_| Vec::new());
        let mut unknown = Vec::with_capacity(headers.len());
        for (name, value) in headers {
            let name_len = u16::try_from(name.as_str().len()).map_err(io::Error::other)?;
            let value_len = u16::try_from(value.as_bytes().len()).map_err(io::Error::other)?;
            if let Some(index) = REQUEST_HEADERS[..20]
                .iter()
                .position(|header| *header == name.as_str())
            {
                known[index].push(HTTP_KNOWN_HEADER {
                    RawValueLength: value_len,
                    pRawValue: value.as_bytes().as_ptr(),
                });
            } else {
                // 保留独立的重复响应头，例如多条 Set-Cookie。
                unknown.push(HTTP_UNKNOWN_HEADER {
                    NameLength: name_len,
                    RawValueLength: value_len,
                    pName: name.as_str().as_ptr(),
                    pRawValue: value.as_bytes().as_ptr(),
                });
            }
        }
        let mut multiple = Vec::new();
        for (index, values) in known.iter_mut().enumerate() {
            match values.as_slice() {
                [] => {}
                [value] => response.Base.Headers.KnownHeaders[index] = *value,
                _ => multiple.push(HTTP_MULTIPLE_KNOWN_HEADERS {
                    HeaderId: index as HTTP_HEADER_ID,
                    Flags: 0,
                    KnownHeaderCount: u16::try_from(values.len()).map_err(io::Error::other)?,
                    KnownHeaders: values.as_mut_ptr(),
                }),
            }
        }
        // 所有响应头数组在同步发送完成前保持存活，且不再扩容。
        let mut response_info: Vec<_> = multiple
            .iter_mut()
            .map(|headers| HTTP_RESPONSE_INFO {
                Type: HttpResponseInfoTypeMultipleKnownHeaders,
                Length: size_of::<HTTP_MULTIPLE_KNOWN_HEADERS>() as u32,
                pInfo: (headers as *mut HTTP_MULTIPLE_KNOWN_HEADERS).cast(),
            })
            .collect();
        response.ResponseInfoCount = response_info.len() as u16;
        response.pResponseInfo = response_info.as_mut_ptr();
        response.Base.Headers.UnknownHeaderCount =
            u16::try_from(unknown.len()).map_err(io::Error::other)?;
        response.Base.Headers.pUnknownHeaders = unknown.as_mut_ptr();
        let mut chunk = HTTP_DATA_CHUNK {
            DataChunkType: HttpDataChunkFromMemory,
            Anonymous: HTTP_DATA_CHUNK_0 {
                FromMemory: HTTP_DATA_CHUNK_0_0 {
                    pBuffer: body.as_ptr().cast_mut().cast(),
                    BufferLength: u32::try_from(body.len()).map_err(io::Error::other)?,
                },
            },
        };
        if !body.is_empty() {
            response.Base.EntityChunkCount = 1;
            response.Base.pEntityChunks = &mut chunk;
        }
        let flags = if disconnect {
            HTTP_SEND_RESPONSE_FLAG_DISCONNECT
        } else {
            0
        };
        let mut bytes_sent = 0;
        check(unsafe {
            HttpSendHttpResponse(
                self.handle,
                request_id,
                flags,
                &response,
                null(),
                &mut bytes_sent,
                null(),
                0,
                null_mut(),
                null(),
            )
        })
    }

    fn reject(&self, request_id: u64, status: StatusCode) -> io::Result<()> {
        let body = status.canonical_reason().unwrap_or("");
        let mut headers = http::HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
        self.send(request_id, status, &headers, body.as_bytes(), true)
    }

    fn worker(&self, service: &Service, runtime: &tokio::runtime::Handle) -> io::Result<()> {
        let mut buffer = vec![0_u64; 2048];
        while self.receive(&mut buffer)? {
            let raw = unsafe { &(*buffer.as_ptr().cast::<HTTP_REQUEST_V2>()).Base };
            {
                let mut state = self.state.lock().expect("请求队列状态锁中毒");
                if state.stopping {
                    unsafe { HttpCancelHttpRequest(self.handle, raw.RequestId, null_mut()) };
                    return Ok(());
                }
                state.active.insert(raw.RequestId);
            }
            let result = self.dispatch(raw, service, runtime);
            let stopping = {
                let mut state = self.state.lock().expect("请求队列状态锁中毒");
                state.active.remove(&raw.RequestId);
                state.stopping
            };
            if stopping {
                return Ok(());
            }
            if let Err(error) = result {
                eprintln!("处理 HTTP.sys 请求失败：{error}");
                unsafe { HttpCancelHttpRequest(self.handle, raw.RequestId, null_mut()) };
            }
        }
        Ok(())
    }

    fn dispatch(
        &self,
        raw: &HTTP_REQUEST_V1,
        service: &Service,
        runtime: &tokio::runtime::Handle,
    ) -> io::Result<()> {
        let mut request = match convert_request(raw) {
            Ok(request) => request,
            Err(_) => return self.reject(raw.RequestId, StatusCode::BAD_REQUEST),
        };
        if let Some(length) = request.headers().get(CONTENT_LENGTH)
            && length
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|length| length > MAX_BODY_SIZE as u64)
        {
            return self.reject(raw.RequestId, StatusCode::PAYLOAD_TOO_LARGE);
        }
        let body = match self.read_body(raw) {
            Ok(body) => body,
            Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                return self.reject(raw.RequestId, StatusCode::PAYLOAD_TOO_LARGE);
            }
            Err(error) => return Err(error),
        };
        request.replace_body(ReqBody::from(body));
        let is_head = request.method() == Method::HEAD;
        let handler = service.hyper_handler(
            request.local_addr().clone(),
            request.remote_addr().clone(),
            request.scheme().clone(),
            None,
            ConnCtrl::new(),
            None,
        );
        let response = runtime.block_on(handler.handle(request)).into_hyper();
        let (mut parts, body) = response.into_parts();
        let body = runtime.block_on(body.collect())?.to_bytes();
        let body_forbidden = parts.status.is_informational()
            || parts.status == StatusCode::NO_CONTENT
            || parts.status == StatusCode::RESET_CONTENT
            || parts.status == StatusCode::NOT_MODIFIED;
        parts.headers.remove(http::header::TRANSFER_ENCODING);
        parts.headers.remove(http::header::TRAILER);
        if !is_head && !body_forbidden {
            parts
                .headers
                .insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
        }
        self.send(raw.RequestId, parts.status, &parts.headers, &body, false)
    }
}

impl Drop for RequestQueue {
    fn drop(&mut self) {
        unsafe {
            if self.group != 0 {
                HttpCloseUrlGroup(self.group);
            }
            if !self.handle.is_null() {
                HttpCloseRequestQueue(self.handle);
            }
            if self.session != 0 {
                HttpCloseServerSession(self.session);
            }
        }
    }
}

pub async fn serve(prefix: &str, service: Service) -> io::Result<()> {
    let queue = Arc::new(RequestQueue::bind(prefix)?);
    let service = Arc::new(service);
    let mut workers = tokio::task::JoinSet::new();
    let count = std::thread::available_parallelism().map_or(2, |count| count.get().clamp(2, 16));
    for _ in 0..count {
        let queue = queue.clone();
        let service = service.clone();
        let runtime = tokio::runtime::Handle::current();
        workers.spawn_blocking(move || queue.worker(&service, &runtime));
    }
    println!("HTTP.sys 已监听 {prefix}\n按 Ctrl+C 停止服务。");
    let result = tokio::select! {
        signal = tokio::signal::ctrl_c() => signal,
        worker = workers.join_next() => worker
            .expect("请求工作线程不能为空")
            .map_err(io::Error::other)
            .and_then(|result| result),
    };
    let shutdown = queue.shutdown();
    let mut result = result.and(shutdown);
    while let Some(worker) = workers.join_next().await {
        result = result.and(worker.map_err(io::Error::other).and_then(|result| result));
    }
    result
}

fn convert_request(raw: &HTTP_REQUEST_V1) -> io::Result<Request> {
    let method = if raw.Verb == HttpVerbUnknown {
        Method::from_bytes(unsafe { bytes(raw.pUnknownVerb, raw.UnknownVerbLength) })
            .map_err(io::Error::other)?
    } else {
        let verbs = [
            "",
            "",
            "",
            "OPTIONS",
            "GET",
            "HEAD",
            "POST",
            "PUT",
            "DELETE",
            "TRACE",
            "CONNECT",
            "TRACK",
            "MOVE",
            "COPY",
            "PROPFIND",
            "PROPPATCH",
            "MKCOL",
            "LOCK",
            "UNLOCK",
            "SEARCH",
        ];
        Method::from_bytes(verbs.get(raw.Verb as usize).unwrap_or(&"").as_bytes())
            .map_err(io::Error::other)?
    };
    let raw_url = unsafe { bytes(raw.pRawUrl, raw.RawUrlLength) };
    let uri = std::str::from_utf8(raw_url).map_err(io::Error::other)?;
    let version = match (raw.Version.MajorVersion, raw.Version.MinorVersion) {
        (1, 0) => Version::HTTP_10,
        (2, _) => Version::HTTP_2,
        (3, _) => Version::HTTP_3,
        _ => Version::HTTP_11,
    };
    let mut request = http::Request::builder()
        .method(method)
        .uri(uri)
        .version(version)
        .body(ReqBody::None)
        .map_err(io::Error::other)?;
    for (index, name) in REQUEST_HEADERS.iter().enumerate() {
        let header = &raw.Headers.KnownHeaders[index];
        if header.RawValueLength != 0 {
            request.headers_mut().append(
                HeaderName::from_static(name),
                HeaderValue::from_bytes(unsafe { bytes(header.pRawValue, header.RawValueLength) })
                    .map_err(io::Error::other)?,
            );
        }
    }
    for index in 0..raw.Headers.UnknownHeaderCount as usize {
        let header = unsafe { &*raw.Headers.pUnknownHeaders.add(index) };
        request.headers_mut().append(
            HeaderName::from_bytes(unsafe { bytes(header.pName, header.NameLength) })
                .map_err(io::Error::other)?,
            HeaderValue::from_bytes(unsafe { bytes(header.pRawValue, header.RawValueLength) })
                .map_err(io::Error::other)?,
        );
    }
    let scheme = if raw.pSslInfo.is_null() {
        http::uri::Scheme::HTTP
    } else {
        http::uri::Scheme::HTTPS
    };
    let mut request = Request::from_hyper(request, scheme);
    unsafe {
        *request.local_addr_mut() = socket_addr(raw.Address.pLocalAddress);
        *request.remote_addr_mut() = socket_addr(raw.Address.pRemoteAddress);
    }
    Ok(request)
}

unsafe fn bytes<'a>(pointer: *const u8, length: u16) -> &'a [u8] {
    if length == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(pointer, length as usize) }
    }
}

unsafe fn socket_addr(address: *const SOCKADDR) -> SocketAddr {
    if address.is_null() {
        return SocketAddr::Unknown;
    }
    unsafe {
        match (*address).sa_family {
            AF_INET => {
                let address = &*address.cast::<SOCKADDR_IN>();
                SocketAddrV4::new(
                    Ipv4Addr::from(address.sin_addr.S_un.S_addr.to_ne_bytes()),
                    u16::from_be(address.sin_port),
                )
                .into()
            }
            AF_INET6 => {
                let address = &*address.cast::<SOCKADDR_IN6>();
                SocketAddrV6::new(
                    Ipv6Addr::from(address.sin6_addr.u.Byte),
                    u16::from_be(address.sin6_port),
                    u32::from_be(address.sin6_flowinfo),
                    address.Anonymous.sin6_scope_id,
                )
                .into()
            }
            _ => SocketAddr::Unknown,
        }
    }
}

fn check(result: u32) -> io::Result<()> {
    if result == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result as i32))
    }
}
