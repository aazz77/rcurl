use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::blocking::multipart::{Form, Part};
use reqwest::blocking::{Client, Response};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RANGE};
use reqwest::{Method, StatusCode, redirect::Policy};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

const MAX_PRETTY_JSON_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Parser, Debug)]
#[command(name = "rcurl", about = "A fuller-featured curl replacement in Rust with streaming download")]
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

    /// Resume transfer using "-" (with -o), e.g. -C -
    #[arg(short = 'C', long = "continue-at")]
    continue_at: Option<String>,

    /// Limit download rate in bytes/sec (supports K, M suffix, e.g. 1M, 512K)
    #[arg(long = "limit-rate")]
    limit_rate: Option<String>,

    /// Abort download if received bytes exceed limit (supports K, M suffix, e.g. 100M)
    #[arg(long = "max-size")]
    max_size: Option<String>,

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

    /// Pretty-print JSON response body when writing to stdout (<= 10 MiB)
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

fn parse_byte_size(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Empty size value".to_string());
    }

    let (num_part, multiplier) = if let Some(n) = trimmed
        .strip_suffix('k')
        .or_else(|| trimmed.strip_suffix('K'))
    {
        (n, 1024_u64)
    } else if let Some(n) = trimmed
        .strip_suffix('m')
        .or_else(|| trimmed.strip_suffix('M'))
    {
        (n, 1024_u64 * 1024)
    } else if let Some(n) = trimmed
        .strip_suffix('g')
        .or_else(|| trimmed.strip_suffix('G'))
    {
        (n, 1024_u64 * 1024 * 1024)
    } else {
        (trimmed, 1_u64)
    };

    let value: u64 = num_part
        .trim()
        .parse()
        .map_err(|_| format!("Invalid byte size: {raw}"))?;

    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("Byte size overflow: {raw}"))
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

fn create_progress_bar(len: Option<u64>, initial_pos: u64) -> ProgressBar {
    match len {
        Some(total) => {
            let pb = ProgressBar::new(total);
            pb.set_position(initial_pos.min(total));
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
            pb.set_position(initial_pos);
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

fn stream_copy(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    pb: Option<&ProgressBar>,
    rate_limit_bps: Option<u64>,
    max_size_bytes: Option<u64>,
    already_received: u64,
) -> Result<u64, Box<dyn std::error::Error>> {
    let mut buf = [0u8; 8192];
    let mut total_copied = already_received;
    let stream_start = Instant::now();

    loop {
        if let Some(limit) = max_size_bytes {
            if total_copied >= limit {
                return Err(format!("Download exceeded max size limit ({limit} bytes)").into());
            }
        }

        let to_read = if let Some(limit) = max_size_bytes {
            let remaining = (limit - total_copied) as usize;
            buf.len().min(remaining)
        } else {
            buf.len()
        };

        let n = reader.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }

        writer.write_all(&buf[..n])?;
        total_copied += n as u64;

        if let Some(bar) = pb {
            bar.inc(n as u64);
        }

        if let Some(bps) = rate_limit_bps {
            if bps > 0 {
                let session_bytes = total_copied - already_received;
                let expected_secs = session_bytes as f64 / bps as f64;
                let elapsed_secs = stream_start.elapsed().as_secs_f64();
                if expected_secs > elapsed_secs {
                    thread::sleep(Duration::from_secs_f64(expected_secs - elapsed_secs));
                }
            }
        }
    }

    Ok(total_copied)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let start = Instant::now();
    let url = normalize_url(&args.url);

    let rate_limit_bps = match &args.limit_rate {
        Some(v) => Some(parse_byte_size(v)?),
        None => None,
    };
    let max_size_bytes = match &args.max_size {
        Some(v) => Some(parse_byte_size(v)?),
        None => None,
    };

    let resume_enabled = matches!(args.continue_at.as_deref(), Some("-"));
    if resume_enabled && args.output.is_none() {
        return Err("Option -C - requires -o <file>".into());
    }

    let existing_len = if resume_enabled {
        if let Some(path) = &args.output {
            if path.exists() {
                path.metadata()?.len()
            } else {
                0
            }
        } else {
            0
        }
    } else {
        0
    };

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

    if existing_len > 0 && !headers.contains_key(RANGE) {
        let range_val = HeaderValue::from_str(&format!("bytes={existing_len}-"))?;
        headers.insert(RANGE, range_val);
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

    let is_partial = resp.status() == StatusCode::PARTIAL_CONTENT;
    let total_expected_len = resp.content_length().map(|len| {
        if is_partial {
            existing_len.saturating_add(len)
        } else {
            len
        }
    });

    if let Some(path) = &args.output {
        if resume_enabled && existing_len > 0 && resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            if !args.silent {
                eprintln!("File already fully downloaded ({existing_len} bytes).");
            }
            if args.show_time {
                eprintln!("time_total: {} ms", start.elapsed().as_millis());
            }
            return Ok(());
        }

        let mut file = if resume_enabled && existing_len > 0 && is_partial {
            OpenOptions::new().create(true).append(true).open(path)?
        } else {
            File::create(path)?
        };

        let initial_pos = if resume_enabled && is_partial {
            existing_len
        } else {
            0
        };

        let pb = if !args.silent {
            Some(create_progress_bar(total_expected_len, initial_pos))
        } else {
            None
        };

        stream_copy(
            &mut resp,
            &mut file,
            pb.as_ref(),
            rate_limit_bps,
            max_size_bytes,
            initial_pos,
        )?;

        if let Some(bar) = pb {
            bar.finish_and_clear();
        }
        file.flush()?;
    } else {
        let mut stdout = io::stdout().lock();

        if args.include || args.head {
            writeln!(stdout, "{:?} {}", resp.version(), resp.status())?;
            for (k, v) in resp.headers() {
                writeln!(stdout, "{}: {}", k, v.to_str().unwrap_or("<binary>"))?;
            }
            writeln!(stdout)?;
        }

        if args.head {
            stdout.flush()?;
            if args.show_time {
                eprintln!("time_total: {} ms", start.elapsed().as_millis());
            }
            return Ok(());
        }

        let can_pretty_json = args.json
            && resp
                .content_length()
                .map(|len| len <= MAX_PRETTY_JSON_BYTES)
                .unwrap_or(true);

        if can_pretty_json {
            let mut raw = String::new();
            resp.read_to_string(&mut raw)?;
            match serde_json::from_str::<Value>(&raw) {
                Ok(val) => writeln!(stdout, "{}", serde_json::to_string_pretty(&val)?)?,
                Err(_) => write!(stdout, "{raw}")?,
            }
        } else {
            stream_copy(
                &mut resp,
                &mut stdout,
                None,
                rate_limit_bps,
                max_size_bytes,
                0,
            )?;
        }

        stdout.flush()?;
    }

    if args.show_time {
        eprintln!("time_total: {} ms", start.elapsed().as_millis());
    }

    Ok(())
}
