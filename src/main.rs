#[cfg(windows)]
mod http_sys;

#[cfg(windows)]
use salvo::prelude::*;

#[cfg(windows)]
#[handler]
async fn index() -> &'static str {
    "Salvo 正在通过 Windows HTTP.sys 提供服务。"
}

#[cfg(windows)]
#[handler]
async fn health() -> &'static str {
    "ok"
}

#[cfg(windows)]
#[handler]
async fn echo(req: &mut Request, res: &mut Response) {
    match req.payload().await {
        Ok(body) => {
            res.headers_mut().insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/octet-stream"),
            );
            res.write_body(body.clone()).expect("写入内存响应失败");
        }
        Err(error) => {
            res.status_code(StatusCode::BAD_REQUEST);
            res.render(format!("读取请求体失败：{error}"));
        }
    }
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let prefix = args
        .next()
        .unwrap_or_else(|| "http://localhost:8080/".to_owned());
    if prefix == "--help" || prefix == "-h" {
        println!(
            "用法：cargo run -- [URL前缀]\n默认：http://localhost:8080/\nURL前缀必须以 / 结尾。按 Ctrl+C 停止服务。"
        );
        return Ok(());
    }
    if args.next().is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "只接受一个 URL 前缀参数",
        ));
    }

    let service = Service::new(
        Router::new()
            .get(index)
            .push(Router::with_path("health").get(health))
            .push(Router::with_path("echo").post(echo)),
    );
    http_sys::serve(&prefix, service).await
}

#[cfg(not(windows))]
fn main() {
    eprintln!("此程序使用 Windows HTTP.sys，只能在 Windows 上运行。");
    std::process::exit(1);
}
