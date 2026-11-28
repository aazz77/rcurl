use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::blocking::multipart::{Form, Part};
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, redirect::Policy};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(name = "rcurl", about = "A fuller-featured curl replacement in Rust")]
struct Args {
    /// Target URL
    url: String,

    /// HTTP method (GET, POST, PUT, DELETE, PATCH, HEAD...)
    #[arg(short = 'X', long = "request", default_value = "GET")]
    method: String,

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

    /// Allow insecure server connections when using SSL/TLS
    #[arg(short = 'k', long = "insecure")]
    insecure: bool,

    /// Silent mode (hide progress bar and non-fatal status)
    #[arg(short = 's', long = "silent")]
    silent: bool,

    /// Verbose mode (print request/response debug info to stderr)
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,

    /// Maximum time in seconds for the whole request
    #[arg(long = "max-time", default_value_t = 30)]
    max_time: u64,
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    let has_body = args.data.is_some() || !args.forms.is_empty();
    let mut method = Method::from_str(&args.method.to_uppercase())?;
    if has_body && args.method.eq_ignore_ascii_case("GET") {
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
        eprintln!("> {} {}", method, args.url);
        for (k, v) in &headers {
            eprintln!("> {}: {}", k, v.to_str().unwrap_or("<binary>"));
        }
    }

    let mut req = client.request(method, &args.url).headers(headers);
    if !args.forms.is_empty() {
        req = req.multipart(build_multipart(&args.forms)?);
    } else if let Some(raw_data) = &args.data {
        req = req.body(load_body(raw_data)?);
    }

    let mut resp = req.send()?;

    if args.verbose {
        eprintln!("< {:?} {}", resp.version(), resp.status());
        for (k, v) in resp.headers() {
            eprintln!("< {}: {}", k, v.to_str().unwrap_or("<binary>"));
        }
    }

    let content_len = resp.content_length();
    let mut out: Box<dyn Write> = match &args.output {
        Some(path) => Box::new(File::create(path)?),
        None => Box::new(io::stdout().lock()),
    };

    if args.include {
        writeln!(out, "{:?} {}", resp.version(), resp.status())?;
        for (k, v) in resp.headers() {
            writeln!(out, "{}: {}", k, v.to_str().unwrap_or("<binary>"))?;
        }
        writeln!(out)?;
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
    } else {
        io::copy(&mut resp, &mut out)?;
    }

    out.flush()?;
    Ok(())
}
