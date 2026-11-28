use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::blocking::multipart::{Form, Part};
use reqwest::blocking::{Client, Response};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, redirect::Policy};
use serde_json::Value;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(name = "rcurl", about = "A fuller-featured curl replacement in Rust")]
struct Args {
    /// Target URL
    url: String,

    /// HTTP method (GET, POST, PUT, DELETE, PATCH, HEAD...)
    #[arg(short = 'X', long = "request", default_value = "GET")]
    method: String,

    /// Fetch headers only (uses HEAD unless -X is specified)
    #[arg(short = 'I', long = "head")]
    head: bool,

    /// Custom header, e.g. -H "Content-Type: application/json"
    #[arg(short = 'H', long = "header")]
    headers: Vec<String>,

    /// Request body data (prefix with @ to read from file, e.g. -d @body.json)
    #[arg(short = 'd', long = "data")]
    data: Option<String>,

    /// Multipart form field, e.g. -F "name=rust" or -F "file=@/path/to/archive.zip"
    #[arg(short = 'F', long = "form")]
    forms: Vec<String>,

    /// Basic auth credentials, e.g. -u "username:password"
    #[arg(short = 'u', long = "user")]
    user: Option<String>,

    /// User-Agent string
    #[arg(short = 'A', long = "user-agent")]
    user_agent: Option<String>,

    /// Include response headers in output
    #[arg(short = 'i', long = "include")]
    include: bool,

    /// Write output to file instead of stdout
    #[arg(short = 'o', long = "output")]
    output: Option<PathBuf>,

    /// Follow HTTP redirects
    #[arg(short = 'L', long = "location")]
    location: bool,

    /// Fail silently (no body) on HTTP errors (status >= 400)
    #[arg(short = 'f', long = "fail")]
    fail: bool,

    /// Allow insecure server connections when using SSL/TLS
    #[arg(short = 'k', long = "insecure")]
    insecure: bool,

    /// Silent mode (hide progress bar and non-fatal status)
    #[arg(short = 's', long = "silent")]
    silent: bool,

    /// Verbose mode (print request/response debug info to stderr)
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,

    /// Pretty-print JSON response body when writing to stdout
    #[arg(long = "json")]
    json: bool,

    /// Print total elapsed time in ms to stderr
    #[arg(long = "time")]
    show_time: bool,

    /// Retry count on network error or 5xx response
    #[arg(long = "retry", default_value_t = 0)]
    retry: u32,

    /// Delay in seconds between retries
    #[arg(long = "retry-delay", default_value_t = 1)]
    retry_delay: u64,

    /// Maximum time in seconds for the whole request
    #[arg(long = "max-time", default_value_t = 30)]
    max_time: u64,
}

fn normalize_url(raw_url: &str) -> String {
    if raw_url.contains("://") {
        raw_url.to_string()
    } else {
        format!("http://{raw_url}")
    }
}

fn parse_headers(raw_headers: &[String]) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for item in raw_headers {
        let (name_str, val_str) = item
            .split_once(':')
            .ok_or_else(|| format!("Invalid header format (expected 'Key: Value'): {item}"))?;

        let name = HeaderName::from_str(name_str.trim())
            .map_err(|e| format!("Invalid header name '{}': {e}", name_str.trim()))?;
        let value = HeaderValue::from_str(val_str.trim())
            .map_err(|e| format!("Invalid header value for '{}': {e}", name_str.trim()))?;

        map.append(name, value);
    }
    Ok(map)
}

fn load_body(raw_data: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if let Some(file_path) = raw_data.strip_prefix('@') {
        let mut buf = Vec::new();
        File::open(file_path)?.read_to_end(&mut buf)?;
        Ok(buf)
    } else {
        Ok(raw_data.as_bytes().to_vec())
    }
}

fn build_multipart(raw_forms: &[String]) -> Result<Form, Box<dyn std::error::Error>> {
    let mut form = Form::new();
    for entry in raw_forms {
        let (key, val) = entry
            .split_once('=')
            .ok_or_else(|| format!("Invalid form field (expected 'key=value' or 'key=@file'): {entry}"))?;

        if let Some(file_path) = val.strip_prefix('@') {
            let path = Path::new(file_path);
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("Invalid file path in -F: {file_path}"))?
                .to_string();

            let mime = mime_guess::from_path(path).first_or_octet_stream();
            let part = Part::file(path)?
                .file_name(file_name)
                .mime_str(mime.as_ref())?;
            form = form.part(key.to_string(), part);
        } else {
            form = form.text(key.to_string(), val.to_string());
        }
    }
    Ok(form)
}

fn create_progress_bar(len: Option<u64>) -> ProgressBar {
    match len {
        Some(total) => {
            let pb = ProgressBar::new(total);
            pb.set_style(
                ProgressStyle::with_template(
                    "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({eta})",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("#>-"),
            );
            pb
        }
        None => {
            let pb = ProgressBar::new_spinner();
            pb.set_style(
                ProgressStyle::with_template("{spinner:.green} [{elapsed_precise}] {bytes}")
                    .unwrap_or_else(|_| ProgressStyle::default_spinner()),
            );
            pb
        }
    }
}

fn send_with_retry(
    client: &Client,
    method: &Method,
    url: &str,
    headers: &HeaderMap,
    raw_data: &Option<String>,
    raw_forms: &[String],
    max_retries: u32,
    retry_delay_secs: u64,
    verbose: bool,
) -> Result<Response, Box<dyn std::error::Error>> {
    let mut attempt = 0u32;
    loop {
        let mut req = client.request(method.clone(), url).headers(headers.clone());
        if !raw_forms.is_empty() {
            req = req.multipart(build_multipart(raw_forms)?);
        } else if let Some(data_str) = raw_data {
            req = req.body(load_body(data_str)?);
        }

        match req.send() {
            Ok(resp) => {
                if resp.status().is_server_error() && attempt < max_retries {
                    attempt += 1;
                    if verbose {
                        eprintln!(
                            "* Server returned {}, retrying ({}/{}) in {}s...",
                            resp.status(),
                            attempt,
                            max_retries,
                            retry_delay_secs
                        );
                    }
                    thread::sleep(Duration::from_secs(retry_delay_secs));
                    continue;
                }
                return Ok(resp);
            }
            Err(err) => {
                if attempt < max_retries {
                    attempt += 1;
                    if verbose {
                        eprintln!(
                            "* Request failed ({err}), retrying ({}/{}) in {}s...",
                            attempt, max_retries, retry_delay_secs
                        );
                    }
                    thread::sleep(Duration::from_secs(retry_delay_secs));
                    continue;
                }
                return Err(Box::new(err));
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let start = Instant::now();
    let url = normalize_url(&args.url);

    let has_body = args.data.is_some() || !args.forms.is_empty();
    let mut method = if args.head && args.method.eq_ignore_ascii_case("GET") {
        Method::HEAD
    } else {
        Method::from_str(&args.method.to_uppercase())?
    };

    if has_body && args.method.eq_ignore_ascii_case("GET") && !args.head {
        method = Method::POST;
    }

    let redirect_policy = if args.location {
        Policy::limited(10)
    } else {
        Policy::none()
    };

    let ua = args
        .user_agent
        .unwrap_or_else(|| concat!("rcurl/", env!("CARGO_PKG_VERSION")).to_string());

    let client = Client::builder()
        .timeout(Duration::from_secs(args.max_time))
        .redirect(redirect_policy)
        .danger_accept_invalid_certs(args.insecure)
        .user_agent(ua)
        .build()?;

    let mut headers = parse_headers(&args.headers)?;
    if let Some(cred) = &args.user {
        let encoded = BASE64.encode(cred.as_bytes());
        let val = HeaderValue::from_str(&format!("Basic {encoded}"))?;
        headers.insert(AUTHORIZATION, val);
    }

    if args.verbose {
        eprintln!("> {} {}", method, url);
        for (k, v) in &headers {
            eprintln!("> {}: {}", k, v.to_str().unwrap_or("<binary>"));
        }
    }

    let mut resp = send_with_retry(
        &client,
        &method,
        &url,
        &headers,
        &args.data,
        &args.forms,
        args.retry,
        args.retry_delay,
        args.verbose,
    )?;

    if args.verbose {
        eprintln!("< {:?} {}", resp.version(), resp.status());
        for (k, v) in resp.headers() {
            eprintln!("< {}: {}", k, v.to_str().unwrap_or("<binary>"));
        }
    }

    if args.fail && resp.status().as_u16() >= 400 {
        eprintln!("rcurl: The requested URL returned error: {}", resp.status());
        std::process::exit(22);
    }

    let content_len = resp.content_length();
    let mut out: Box<dyn Write> = match &args.output {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(io::stdout().lock()),
    };

    if args.include || args.head {
        writeln!(out, "{:?} {}", resp.version(), resp.status())?;
        for (k, v) in resp.headers() {
            writeln!(out, "{}: {}", k, v.to_str().unwrap_or("<binary>"))?;
        }
        writeln!(out)?;
    }

    if args.head {
        out.flush()?;
        if args.show_time {
            eprintln!("time_total: {} ms", start.elapsed().as_millis());
        }
        return Ok(());
    }

    let show_bar = args.output.is_some() && !args.silent;
    if show_bar {
        let pb = create_progress_bar(content_len);
        let mut buf = [0u8; 8192];
        loop {
            let n = resp.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            pb.inc(n as u64);
        }
        pb.finish_and_clear();
    } else if args.json && args.output.is_none() {
        let mut raw = String::new();
        resp.read_to_string(&mut raw)?;
        match serde_json::from_str::<Value>(&raw) {
            Ok(val) => writeln!(out, "{}", serde_json::to_string_pretty(&val)?)?,
            Err(_) => write!(out, "{raw}")?,
        }
    } else {
        io::copy(&mut resp, &mut out)?;
    }

    out.flush()?;

    if args.show_time {
        eprintln!("time_total: {} ms", start.elapsed().as_millis());
    }

    Ok(())
}
