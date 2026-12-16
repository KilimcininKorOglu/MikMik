use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use super::files::human_bytes;
use super::{Runtime, ToolOutput};
use crate::session_title::js_space;

const MAX_PAGES: u32 = 20;
const FREE_PAGES: u64 = 10;
const WHOLE_MAX_BYTES: u64 = 20_971_520;
const EXTRACT_MAX_BYTES: u64 = 104_857_600;
const PDFINFO_TIMEOUT: Duration = Duration::from_millis(10_000);
const PDFTOPPM_TIMEOUT: Duration = Duration::from_millis(120_000);
const PDFTOPPM_PROBE_TIMEOUT: Duration = Duration::from_millis(5_000);
const DOCUMENTLESS_MODELS: [&str; 3] = ["claude-3-opus", "claude-3-sonnet", "claude-3-haiku"];

const PDFTOPPM_MISSING: &str = "pdftoppm is not installed. Install poppler-utils (e.g. `brew \
install poppler` or `apt-get install poppler-utils`) to enable PDF page rendering.";

static RANGE: LazyLock<Regex> = LazyLock::new(|| {
    let space = r"[\t-\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";
    Regex::new(&format!(r"^([0-9]{{1,9}})(?:{space}*(-){space}*([0-9]{{1,9}})?)?$")).unwrap()
});
static PAGE_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    let space = r"[\t-\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";
    Regex::new(&format!(r"(?m)^Pages:{space}+([0-9]+)")).unwrap()
});
static RANGE_REFUSAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Wrong page range given.*last page \(([0-9]+)\)").unwrap());
static CORRUPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)damaged|corrupt|invalid|Syntax Error(?: \([0-9]+\))?: Couldn't (?:find trailer dictionary|read xref table)")
        .unwrap()
});
static COMMAND_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:Command Line Error|Internal Error)(?: \([0-9]+\))?: ").unwrap());

pub(super) fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

fn page_request(asked: &str) -> Result<(u32, u32), String> {
    let invalid = || {
        format!(
            "Invalid pages parameter: \"{asked}\". Give one page (\"3\") or one range (\"1-5\"), \
not a list. To read several pages or ranges, read each one separately. Pages are 1-indexed."
        )
    };
    let captures = RANGE.captures(asked.trim_matches(js_space)).ok_or_else(invalid)?;
    let number = |text: &str| text.parse::<u32>().map_err(|_| invalid());
    let first = number(&captures[1])?;
    let last = match (captures.get(2), captures.get(3)) {
        (_, Some(last)) => Some(number(last.as_str())?),
        (Some(_), None) => None,
        (None, None) => Some(first),
    };
    if first < 1 || last.is_some_and(|last| last < first) {
        return Err(invalid());
    }
    match last {
        Some(last) if last - first < MAX_PAGES => Ok((first, last)),
        _ => Err(format!(
            "Page range \"{asked}\" exceeds maximum of {MAX_PAGES} pages per request. Please use a smaller range."
        )),
    }
}

fn pages_asked(input: &Value) -> Option<&str> {
    input
        .get("pages")
        .and_then(Value::as_str)
        .filter(|asked| !asked.trim_matches(js_space).is_empty())
}

pub(crate) fn read_pages_guard(input: &Value) -> Option<ToolOutput> {
    page_request(pages_asked(input)?).err().map(ToolOutput::err)
}

enum Ran {
    Missing,
    TimedOut { stderr: String },
    Exited { code: Option<i32>, stdout: Vec<u8>, stderr: String },
}

async fn run(program: &str, args: &[&str], input: Option<(&[u8], &[u8])>, limit: Duration) -> Ran {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut command = crate::platform::command_async(program);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    command
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return Ran::Missing;
    };
    let stdin = child.stdin.take();
    let (Some(mut stdout_pipe), Some(mut stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        return Ran::Exited { code: None, stdout: Vec::new(), stderr: String::new() };
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let finished = tokio::time::timeout(limit, async {
        let feed = async {
            if let (Some(mut stdin), Some((header, input))) = (stdin, input) {
                if !header.is_empty() && stdin.write_all(header).await.is_err() {
                    return;
                }
                let _ = stdin.write_all(input).await;
                let _ = stdin.shutdown().await;
            }
        };
        let (_, _, _, status) = tokio::join!(
            feed,
            stdout_pipe.read_to_end(&mut stdout),
            stderr_pipe.read_to_end(&mut stderr),
            child.wait(),
        );
        status
    })
    .await;
    match finished {
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(6_000), child.wait()).await;
            let _ = tokio::time::timeout(Duration::from_millis(2_000), stderr_pipe.read_to_end(&mut stderr)).await;
            Ran::TimedOut { stderr: String::from_utf8_lossy(&stderr).into_owned() }
        }
        Ok(status) => Ran::Exited {
            code: status.ok().and_then(|status| status.code()),
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PdfinfoFailure {
    Timeout,
    NotFound,
    NoExitStatus,
    NonzeroExit(i32),
    NoPageCount,
    NotRun,
}

impl PdfinfoFailure {
    fn describe(self) -> String {
        match self {
            Self::Timeout => "pdfinfo timed out".into(),
            Self::NotFound => "pdfinfo was not found".into(),
            Self::NoExitStatus => "pdfinfo did not run to completion".into(),
            Self::NonzeroExit(code) => format!("pdfinfo failed (exit code {code})"),
            Self::NoPageCount => "pdfinfo did not report a page count".into(),
            Self::NotRun => "pdfinfo was not run".into(),
        }
    }
}

async fn page_count(bytes: &[u8]) -> Result<u64, PdfinfoFailure> {
    if crate::platform::which("pdfinfo").is_none() {
        return Err(PdfinfoFailure::NotFound);
    }
    if bytes.len() as u64 > EXTRACT_MAX_BYTES {
        return Err(PdfinfoFailure::NotRun);
    }
    match run("pdfinfo", &["-"], Some((&[], bytes)), PDFINFO_TIMEOUT).await {
        Ran::Missing => Err(PdfinfoFailure::NotFound),
        Ran::TimedOut { .. } => Err(PdfinfoFailure::Timeout),
        Ran::Exited { code: Some(0), stdout, .. } => PAGE_COUNT
            .captures(&String::from_utf8_lossy(&stdout))
            .and_then(|captures| captures[1].parse().ok())
            .ok_or(PdfinfoFailure::NoPageCount),
        Ran::Exited { code: Some(code), .. } => Err(PdfinfoFailure::NonzeroExit(code)),
        Ran::Exited { code: None, .. } => Err(if crate::platform::which("pdfinfo").is_none() {
            PdfinfoFailure::NotFound
        } else {
            PdfinfoFailure::NoExitStatus
        }),
    }
}

async fn pdftoppm_available() -> bool {
    static AVAILABLE: AtomicBool = AtomicBool::new(false);
    if AVAILABLE.load(Ordering::Relaxed) {
        return true;
    }
    let available = match run("pdftoppm", &["-v"], None, PDFTOPPM_PROBE_TIMEOUT).await {
        Ran::Exited { code: Some(0), .. } => true,
        Ran::Exited { code, stderr, .. } => code != Some(127) && !stderr.is_empty(),
        Ran::TimedOut { stderr } => !stderr.is_empty(),
        Ran::Missing => false,
    };
    if available {
        AVAILABLE.store(true, Ordering::Relaxed);
    }
    available
}

#[cfg(windows)]
use super::powershell::desktop_shell;

enum Renderer {
    Poppler,
    #[cfg(windows)]
    WinRt,
}

async fn renderer() -> Option<Renderer> {
    if pdftoppm_available().await {
        return Some(Renderer::Poppler);
    }
    #[cfg(windows)]
    if desktop_shell().is_some() {
        return Some(Renderer::WinRt);
    }
    None
}

// Windows.Data.Pdf is projected by Desktop PowerShell, not pwsh. Pass
// the approved bytes, never the source path, and keep user data out of
// the command line. WinRT scales to the display DPI even off screen.
#[cfg(windows)]
const WINRT_RENDER: &str = r#"
$ErrorActionPreference='Stop'
try {
    [void][Reflection.Assembly]::Load('System.Runtime.WindowsRuntime, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b77a5c561934e089')
    $pdf=[Windows.Data.Pdf.PdfDocument,Windows.Data.Pdf,ContentType=WindowsRuntime]
    $encoder=[Windows.Graphics.Imaging.BitmapEncoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
    $asTask=[WindowsRuntimeSystemExtensions].GetMethods().Where({$_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1})
    $ofLoad=$asTask.Where({$_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'})[0].MakeGenericMethod($pdf)
    $ofRender=$asTask.Where({$_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction'})[0]
    $stdin=[IO.MemoryStream]::new()
    [Console]::OpenStandardInput().CopyTo($stdin)
    $lineEnd=[Array]::IndexOf($stdin.GetBuffer(),[byte]10)
    $asked=[Text.Encoding]::UTF8.GetString($stdin.GetBuffer(),0,$lineEnd).Split('|')
    $bytes=[IO.MemoryStream]::new($stdin.GetBuffer(),$lineEnd+1,$stdin.Length-$lineEnd-1)
    $load=$ofLoad.Invoke($null,@($pdf::LoadFromStreamAsync([IO.WindowsRuntimeStreamExtensions]::AsRandomAccessStream($bytes))))
    try { $load.Wait() } catch {
        if ($load.Exception.InnerException.HResult -ne 0x8007052B) { exit 98 }
        [Console]::Error.WriteLine('Incorrect password')
        exit 99
    }
    $document=$load.Result
    $first=[long]$asked[0]
    $last=[Math]::Min([long]$asked[1],[long]$document.PageCount)
    if ($first -gt $last) {
        [Console]::Error.WriteLine('Wrong page range given: the first page can not be after the last page ('+$last+').')
        exit 99
    }
    $draw={
        param($page,$format,$width,$height)
        $options=[Windows.Data.Pdf.PdfPageRenderOptions,Windows.Data.Pdf,ContentType=WindowsRuntime]::new()
        $options.BitmapEncoderId=$format
        $options.DestinationWidth=[Math]::Max(1.0,$width)
        $options.DestinationHeight=[Math]::Max(1.0,$height)
        $image=[IO.MemoryStream]::new()
        $ofRender.Invoke($null,@($page.RenderToStreamAsync([IO.WindowsRuntimeStreamExtensions]::AsRandomAccessStream($image),$options))).Wait()
        $image
    }
    $probe=$document.GetPage($first-1)
    $displayScale=[BitConverter]::ToInt32($draw.InvokeReturnAsIs($probe,$encoder::BmpEncoderId,100,100).ToArray(),18)/100
    $probe.Dispose()
    $digits='D'+$document.PageCount.ToString().Length
    for ($n=$first;$n -le $last;$n++) {
        $page=$document.GetPage($n-1)
        $scale=[Math]::Min(100/96,4000/[Math]::Max($page.Size.Width,$page.Size.Height))/$displayScale
        [IO.File]::WriteAllBytes($asked[2]+'-'+$n.ToString($digits)+'.jpg',$draw.InvokeReturnAsIs($page,$encoder::JpegEncoderId,$page.Size.Width*$scale,$page.Size.Height*$scale).ToArray())
        $page.Dispose()
    }
} catch { exit 98 }
"#;

#[cfg(any(windows, test))]
fn winrt_header(prefix: &Path, first: u32, last: u32) -> Option<String> {
    let prefix = prefix.to_str().filter(|path| !path.contains(['|', '\r', '\n']))?;
    Some(format!("{first}|{last}|{prefix}\n"))
}

#[cfg(windows)]
async fn render_windows(bytes: &[u8], prefix: &Path, first: u32, last: u32) -> Ran {
    let Some(header) = winrt_header(prefix, first, last) else { return Ran::Missing };
    let args = ["-NoProfile", "-NonInteractive", "-InputFormat", "Text", "-Command", WINRT_RENDER];
    let Some(shell) = desktop_shell().and_then(Path::to_str) else { return Ran::Missing };
    match run(shell, &args, Some((header.as_bytes(), bytes)), PDFTOPPM_TIMEOUT).await {
        result @ Ran::Exited { code: Some(0 | 99), .. } => result,
        _ => Ran::Missing,
    }
}

async fn render_poppler(bytes: &[u8], prefix: &Path, first: u32, last: u32) -> Ran {
    let (first_arg, last_arg) = (first.to_string(), last.to_string());
    let prefix_arg = prefix.to_string_lossy();
    let args = ["-jpeg", "-r", "100", "-f", first_arg.as_str(), "-l", last_arg.as_str(), "-", prefix_arg.as_ref()];
    run("pdftoppm", &args, Some((&[], bytes)), PDFTOPPM_TIMEOUT).await
}

fn poppler_escape(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if !(32..127).contains(&byte) {
                format!("<{byte:02x}>")
            } else {
                char::from(byte).to_string()
            }
        })
        .collect()
}

fn render_failure(stderr: &str, input: &Path, prefix: &Path, first: u32, last: u32) -> String {
    let passthrough = || format!("pdftoppm failed: {stderr}").trim_matches(js_space).to_string();
    let lines: Vec<&str> = stderr.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    if lines.iter().any(|line| {
        line.starts_with("Could not write image to ") && line.trim_end_matches(js_space).ends_with("; exiting")
    }) {
        return passthrough();
    }
    let input = input.to_string_lossy();
    let prefix = prefix.to_string_lossy();
    let text = lines
        .join("\n")
        .replace(&poppler_escape(&input), " ")
        .replace(input.as_ref(), " ")
        .replace(&poppler_escape(&prefix), " ")
        .replace(prefix.as_ref(), " ");
    if text.to_lowercase().contains("password") {
        return "PDF is password-protected. Please provide an unprotected version.".into();
    }
    if let Some(count) = RANGE_REFUSAL.captures(&text).and_then(|captures| captures[1].parse::<u64>().ok()) {
        if count == 0 {
            return "PDF reports 0 pages (empty page tree). The PDF may be invalid.".into();
        }
        let subject = if first == last { format!("page {first}") } else { format!("pages {first}-{last}") };
        let noun = if count == 1 { "page" } else { "pages" };
        let example = count.min(MAX_PAGES.into());
        return format!(
            "Requested {subject} is outside the document (PDF has {count} {noun}). Use a range within \
1-{count}, maximum {MAX_PAGES} pages per request (e.g. pages: \"1-{example}\")."
        );
    }
    if CORRUPT.is_match(&text) {
        return "PDF file is corrupted or invalid.".into();
    }
    let first_line = lines.first().copied().unwrap_or("");
    if first_line.starts_with("Permission Error: ") && !lines.iter().any(|line| COMMAND_ERROR.is_match(line)) {
        return format!("Could not render PDF: {first_line}");
    }
    passthrough()
}

#[derive(Clone, Copy)]
struct Document<'a> {
    path: &'a Path,
    io_path: &'a Path,
    bytes: &'a [u8],
}

async fn read_pages(
    rt: &Runtime,
    session_id: &str,
    document: &Document<'_>,
    (first, last): (u32, u32),
    total_pages: Option<u64>,
) -> ToolOutput {
    let Document { path, io_path, bytes } = *document;
    if bytes.is_empty() {
        return ToolOutput::err_bare(format!("PDF file is empty: {}", io_path.display()));
    }
    if bytes.len() as u64 > EXTRACT_MAX_BYTES {
        return ToolOutput::err_bare(format!(
            "PDF file exceeds maximum allowed size for text extraction ({}).",
            human_bytes(EXTRACT_MAX_BYTES)
        ));
    }
    let Some(renderer) = renderer().await else {
        return ToolOutput::err_bare(PDFTOPPM_MISSING);
    };
    let dir = rt
        .project_dir
        .join(session_id)
        .join("tool-results")
        .join(format!("pdf-{}", uuid::Uuid::new_v4()));
    let shown = dir.to_string_lossy();
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return ToolOutput::err_bare(crate::node_path::node_error(&error, "mkdir", &shown));
    }
    let prefix = dir.join("page");
    let rendered = match renderer {
        Renderer::Poppler => render_poppler(bytes, &prefix, first, last).await,
        #[cfg(windows)]
        Renderer::WinRt => render_windows(bytes, &prefix, first, last).await,
    };
    match rendered {
        Ran::Missing => {
            let _ = std::fs::remove_dir_all(&dir);
            return ToolOutput::err_bare(PDFTOPPM_MISSING);
        }
        Ran::Exited { code: Some(0), .. } => {}
        Ran::TimedOut { stderr } | Ran::Exited { stderr, .. } => {
            let _ = std::fs::remove_dir_all(&dir);
            return ToolOutput::err_bare(render_failure(&stderr, io_path, &prefix, first, last));
        }
    }
    let mut names: Vec<String> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".jpg"))
            .collect(),
        Err(error) => return ToolOutput::err_bare(crate::node_path::node_error(&error, "scandir", &shown)),
    };
    names.sort();
    if names.is_empty() {
        return ToolOutput::err_bare("pdftoppm produced no output pages. The PDF may be invalid.");
    }
    let limits = crate::image_input::limits_for(&rt.model.lock().unwrap_or_else(|error| error.into_inner()));
    let count = names.len() as u64;
    let mut text = format!(
        "PDF pages extracted: {count} page(s) from {} ({})",
        path.display(),
        human_bytes(bytes.len() as u64)
    );
    if let Some(total) = total_pages {
        text.push_str(&format!(
            ". This PDF has {total} pages. These are pages 1-{count}. Use the pages parameter to read other pages (e.g., pages: \"{}-{}\").",
            count + 1,
            (2 * count).min(total)
        ));
    }
    let mut blocks = vec![json!({ "type": "text", "text": text })];
    for (number, name) in (u64::from(first)..).zip(&names) {
        let page_path = dir.join(name);
        let page = match std::fs::read(&page_path) {
            Ok(page) => page,
            Err(error) => {
                return ToolOutput::err_bare(crate::node_path::node_error(&error, "open", &page_path.to_string_lossy()));
            }
        };
        let block = crate::image_input::image_block(&page, &limits).block;
        if block.get("type").and_then(Value::as_str) == Some("image") {
            blocks.push(block);
            continue;
        }
        let reason = block.get("text").and_then(Value::as_str).unwrap_or("");
        let reason = reason
            .strip_prefix("[Image could not be processed:")
            .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
            .unwrap_or(reason);
        let reason = reason.strip_suffix(']').unwrap_or(reason);
        let detail = if reason.is_empty() { String::new() } else { format!(": {reason}") };
        blocks.push(json!({
            "type": "text",
            "text": format!("[Page {number} could not be processed as an image{detail}]"),
        }));
    }
    let mut output = ToolOutput::ok(text);
    output.blocks = Some(Value::Array(blocks));
    let mut result = json!({
        "type": "parts",
        "file": {
            "filePath": path.to_string_lossy(),
            "originalSize": bytes.len(),
            "outputDir": dir.to_string_lossy(),
            "count": count,
        },
        "firstPage": first,
    });
    if let Some(total) = total_pages {
        result["totalPages"] = json!(total);
    }
    output.result = Some(result);
    output
}

pub(crate) fn release_pages(result: Option<&Value>) {
    let Some(dir) = result
        .filter(|result| result.get("type").and_then(Value::as_str) == Some("parts"))
        .and_then(|result| result.pointer("/file/outputDir"))
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .map(Path::new)
    else {
        return;
    };
    let ours = dir.file_name().is_some_and(|name| name.to_string_lossy().starts_with("pdf-"))
        && dir.parent().and_then(Path::file_name).is_some_and(|name| name == "tool-results");
    if ours {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn read_whole(document: &Document<'_>) -> ToolOutput {
    let Document { path, io_path, bytes } = *document;
    if bytes.is_empty() {
        return ToolOutput::err_bare(format!("PDF file is empty: {}", io_path.display()));
    }
    if bytes.len() as u64 > WHOLE_MAX_BYTES {
        return ToolOutput::err_bare(format!(
            "PDF file exceeds maximum allowed size of {}.",
            human_bytes(WHOLE_MAX_BYTES)
        ));
    }
    if !bytes.starts_with(b"%PDF-") {
        return ToolOutput::err_bare(format!("File is not a valid PDF (missing %PDF- header): {}", io_path.display()));
    }
    let file_path = path.to_string_lossy();
    let text = format!("PDF file read: {file_path} ({})", human_bytes(bytes.len() as u64));
    let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
    let mut output = ToolOutput::ok(text.clone());
    output.blocks = Some(json!([
        { "type": "text", "text": text },
        { "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": data } },
    ]));
    output.result = Some(json!({
        "type": "pdf",
        "file": { "filePath": file_path, "base64": data, "originalSize": bytes.len() },
    }));
    output
}

pub(super) async fn mention_attachment(rt: &Runtime, path: &Path, bytes: &[u8], size: u64) -> Option<crate::file_mentions::FileMention> {
    use crate::api::ContentBlock;

    let model_reads_by_page = needs_page_reads(rt);
    let count = if bytes.is_empty() { Err(PdfinfoFailure::NotRun) } else { page_count(bytes).await };
    let large = match count {
        Ok(pages) => pages > FREE_PAGES,
        Err(failure) => size.div_ceil(102_400) > FREE_PAGES || unknown_count_refused(size, failure).await,
    };
    let file_path = path.to_string_lossy();
    let shown = crate::file_mentions::reminder_path(&file_path);
    let Some(text) = pdf_reference(&shown, count.as_ref().ok().copied(), size, large, model_reads_by_page) else {
        if bytes.is_empty() || size > WHOLE_MAX_BYTES {
            return None;
        }
        let mut output = ToolOutput::ok(format!("PDF file read: {shown} ({})", human_bytes(size)));
        output.result = Some(json!({"type": "pdf", "file": {
            "filePath": file_path,
            "base64": "",
            "originalSize": size,
        }}));
        return crate::file_mentions::media_attachment(rt, path, None, output, None);
    };
    let pages = count.ok();
    let whole_refused = model_reads_by_page && !large;
    let mut attachment = json!({
        "type": "pdf_reference",
        "filename": file_path,
        "pageCount": pages,
        "fileSize": size,
        "displayPath": crate::file_mentions::display_path(rt, path),
    });
    if model_reads_by_page {
        attachment["modelReadsByPage"] = json!(true);
    }
    if whole_refused {
        attachment["wholeRefusedByModel"] = json!(true);
    }
    Some(crate::file_mentions::FileMention {
        attachment,
        blocks: vec![ContentBlock::text(format!("<system-reminder>\n{text}\n</system-reminder>"))],
        reference: None,
    })
}

fn pdf_reference(shown: &str, pages: Option<u64>, size: u64, large: bool, model_reads_by_page: bool) -> Option<String> {
    if !large && !model_reads_by_page { return None; }
    let whole_refused = model_reads_by_page && !large;
    let shown_size = human_bytes(size);
    let label = match pages {
        Some(pages) => format!("{pages} {}", if pages == 1 { "page" } else { "pages" }),
        None => "page count unknown".into(),
    };
    let mut text = format!("PDF file: {shown} ({label}, {shown_size}). ");
    match pages {
        Some(pages) if model_reads_by_page && pages > 0 => {
            text.push_str("You have NOT seen this file: none of its content is in this conversation. ");
            if whole_refused {
                text.push_str(&format!("This model cannot be sent a PDF file, only its pages as images. Before you write anything else, call the Read tool with file_path set to this path and pages: \"1-{pages}\", as a tool call and not as text; that reads all of it. A call without pages fails. Do not describe, quote or summarise the file until the tool has returned its pages."));
            } else {
                text.push_str("Before you write anything else, call the Read tool with file_path set to this path and a range of a few pages (for example pages: \"1-5\"), as a tool call and not as text. A call without pages fails. Then read on, about five pages a call (20 at most), until you have seen what the request needs. Do not describe, quote or summarise any page that the tool has not returned. If you answer from part of the file, tell the user which pages you read.");
            }
        }
        _ => {
            if pages.is_none() {
                let reason = if whole_refused { "this model cannot be sent a PDF file, only its pages as images, so a read without pages will fail" } else { "it may be too long" };
                text.push_str(&format!("It was not attached because {reason}. Use the Read tool with the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). "));
            } else {
                text.push_str(if whole_refused { "This model cannot be sent a PDF file, only its pages as images. " } else { "This PDF is too large to read all at once. " });
                text.push_str("You MUST use the Read tool with the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). Do NOT call Read without the pages parameter or it will fail. ");
            }
            if pages.is_none() || !whole_refused {
                text.push_str("Start by reading the first few pages to understand the structure, then read more as needed. ");
            }
            text.push_str("Maximum 20 pages per request.");
        }
    }
    Some(text)
}

fn needs_page_reads(rt: &Runtime) -> bool {
    rt.model.lock().is_ok_and(|model| {
        DOCUMENTLESS_MODELS.iter().any(|needle| {
            model.as_bytes().windows(needle.len()).any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
        })
    })
}

pub(super) async fn read(
    rt: &Runtime,
    session_id: &str,
    path: &Path,
    bytes: &[u8],
    input: &Value,
    allow_artifacts: bool,
) -> ToolOutput {
    let io_path = crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let document = Document { path, io_path: &io_path, bytes };
    let artifacts_refused = || {
        ToolOutput::err(
            "PDF page extraction is unavailable for workflow-origin agents because it creates shared artifacts.",
        )
    };
    if let Some(asked) = pages_asked(input) {
        let range = match page_request(asked) {
            Ok(range) => range,
            Err(message) => return ToolOutput::err_bare(message),
        };
        if !allow_artifacts {
            return artifacts_refused();
        }
        return read_pages(rt, session_id, &document, range, None).await;
    }
    match page_count(bytes).await {
        Ok(count) if count > FREE_PAGES => {
            if crate::usage_credits::truthy(crate::config::growthbook_feature("tengu_misty_sunbeam").as_ref()) {
                if !allow_artifacts {
                    return artifacts_refused();
                }
                return read_pages(rt, session_id, &document, (1, FREE_PAGES as u32), Some(count)).await;
            }
            return ToolOutput::err_bare(format!(
                "This PDF has {count} pages, which is too many to read at once. Use the pages parameter to read \
specific page ranges (e.g., pages: \"1-5\"). Maximum {MAX_PAGES} pages per request."
            ));
        }
        Ok(_) => {}
        Err(failure) => {
            let size = bytes.len() as u64;
            if unknown_count_refused(size, failure).await {
                return ToolOutput::err_bare(format!(
                    "This PDF's page count is unknown ({}). At {} it may be too long to read whole. Use the pages \
parameter to read specific page ranges (e.g., pages: \"1-5\"). Maximum {MAX_PAGES} pages per request.",
                    failure.describe(),
                    human_bytes(size)
                ));
            }
        }
    }
    if needs_page_reads(rt) {
        return ToolOutput::err_bare(format!(
            "Reading full PDFs is not supported with this model. Use a newer model (Sonnet 3.5 v2 or later), \
or use the pages parameter to read specific page ranges (e.g., pages: \"1-5\", maximum {MAX_PAGES} pages per \
request). Page extraction requires poppler-utils: install with `brew install poppler` on macOS or `apt-get \
install poppler-utils` on Debian/Ubuntu."
        ));
    }
    read_whole(&document)
}

async fn unknown_count_refused(size: u64, failure: PdfinfoFailure) -> bool {
    let threshold = crate::config::growthbook_feature("tengu_immutable_tide").and_then(|value| value.as_f64());
    if threshold.is_none_or(|threshold| threshold <= 0.0 || size as f64 <= threshold) {
        return false;
    }
    if matches!(failure, PdfinfoFailure::NonzeroExit(_) | PdfinfoFailure::NoExitStatus | PdfinfoFailure::NotRun) {
        return false;
    }
    renderer().await.is_some()
}

#[cfg(test)]
mod tests {
    use super::{page_request, render_failure, PdfinfoFailure};

    #[test]
    fn pdf_reference_requires_large_file_or_page_only_model() {
        assert_eq!(super::pdf_reference("x.pdf", Some(1), 1280, false, false), None);
        assert_eq!(super::pdf_reference("x.pdf", Some(1), 1280, false, true).unwrap(), "PDF file: x.pdf (1 page, 1.3KB). You have NOT seen this file: none of its content is in this conversation. This model cannot be sent a PDF file, only its pages as images. Before you write anything else, call the Read tool with file_path set to this path and pages: \"1-1\", as a tool call and not as text; that reads all of it. A call without pages fails. Do not describe, quote or summarise the file until the tool has returned its pages.");
        assert_eq!(super::pdf_reference("x.pdf", Some(11), 1024, true, false).unwrap(), "PDF file: x.pdf (11 pages, 1KB). This PDF is too large to read all at once. You MUST use the Read tool with the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). Do NOT call Read without the pages parameter or it will fail. Start by reading the first few pages to understand the structure, then read more as needed. Maximum 20 pages per request.");
    }
    use std::path::Path;

    #[test]
    fn winrt_pdf_range_keeps_unicode_and_rejects_header_injection() {
        assert_eq!(super::winrt_header(Path::new(r"C:\My 文件\page"), 3, 5).unwrap(), "3|5|C:\\My 文件\\page\n");
        for invalid in ["page|extra", "page\nother", "page\rother"] {
            assert!(super::winrt_header(Path::new(invalid), 1, 2).is_none());
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn winrt_clips_to_last_page_and_reports_out_of_range() {
        use super::{desktop_shell, render_windows, Ran};
        if desktop_shell().is_none() {
            return;
        }
        let mut pdf = String::from("%PDF-1.4\n");
        let mut xref = String::from("xref\n0 4\n0000000000 65535 f \n");
        for (id, object) in [
            (1, "/Type /Catalog /Pages 2 0 R"),
            (2, "/Type /Pages /Kids [3 0 R] /Count 1"),
            (3, "/Type /Page /Parent 2 0 R /MediaBox [0 0 72 72] /Resources << >>"),
        ] {
            xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
            pdf.push_str(&format!("{id} 0 obj\n<< {object} >>\nendobj\n"));
        }
        pdf.push_str(&format!("{xref}trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n", pdf.len()));
        let dir = std::env::temp_dir().join(format!("pdf é'$-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let prefix = dir.join("page");
        let rendered = render_windows(pdf.as_bytes(), &prefix, 1, 2).await;
        let jpeg = std::fs::read(dir.join("page-1.jpg"));
        let extra = dir.join("page-2.jpg").exists();
        let outside = render_windows(pdf.as_bytes(), &prefix, 2, 2).await;
        std::fs::remove_dir_all(dir).unwrap();
        assert!(matches!(rendered, Ran::Exited { code: Some(0), .. }));
        assert!(jpeg.unwrap().starts_with(&[0xff, 0xd8, 0xff]));
        assert!(!extra);
        let Ran::Exited { code: Some(99), stderr, .. } = outside else { panic!("expected a range error") };
        assert!(render_failure(&stderr, Path::new("source.pdf"), &prefix, 2, 2).contains("PDF has 1 page)"));
    }

    #[test]
    fn rendered_pages_go_once_the_call_is_done() {
        let base = std::env::temp_dir().join(format!("pdf-release-{}", uuid::Uuid::new_v4()));
        let pages = base.join("tool-results").join(format!("pdf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::write(pages.join("page-1.jpg"), b"jpg").unwrap();
        let other = base.join("keep");
        std::fs::create_dir_all(&other).unwrap();
        super::release_pages(Some(&serde_json::json!({"type": "parts", "file": {"outputDir": other.to_string_lossy()}})));
        super::release_pages(Some(&serde_json::json!({"type": "text", "file": {"outputDir": pages.to_string_lossy()}})));
        assert!(other.is_dir() && pages.is_dir());
        super::release_pages(Some(&serde_json::json!({"type": "parts", "file": {"outputDir": pages.to_string_lossy()}})));
        assert!(!pages.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn page_requests_follow_the_reference_grammar() {
        assert_eq!(page_request("3"), Ok((3, 3)));
        assert_eq!(page_request(" 1 - 5 "), Ok((1, 5)));
        assert_eq!(page_request("\u{feff}2-2"), Ok((2, 2)));
        assert_eq!(page_request("1-20"), Ok((1, 20)));
        for invalid in ["0", "5-3", "1,3", "a", "-2", "1--2", "1234567890", "1 2"] {
            assert!(page_request(invalid).unwrap_err().starts_with("Invalid pages parameter"), "{invalid}");
        }
        for oversized in ["1-21", "1-", "4 -"] {
            assert!(page_request(oversized).unwrap_err().starts_with("Page range"), "{oversized}");
        }
    }

    #[test]
    fn poppler_failures_map_to_reference_messages() {
        let input = Path::new("/docs/report.pdf");
        let prefix = Path::new("/out/page");
        let refusal = "Wrong page range given: the first page (30) can not be after the last page (25).\n";
        assert_eq!(
            render_failure(refusal, input, prefix, 30, 30),
            "Requested page 30 is outside the document (PDF has 25 pages). Use a range within 1-25, maximum 20 pages per request (e.g. pages: \"1-20\")."
        );
        assert!(render_failure(refusal, input, prefix, 30, 31).starts_with("Requested pages 30-31 "));
        assert_eq!(
            render_failure("Command Line Error: Incorrect password\n", input, prefix, 1, 1),
            "PDF is password-protected. Please provide an unprotected version."
        );
        assert_eq!(
            render_failure("Syntax Error (12): Couldn't read xref table\n", input, prefix, 1, 1),
            "PDF file is corrupted or invalid."
        );
        assert_eq!(
            render_failure("Could not write image to /corrupt/page-1.jpg; exiting\n", input, Path::new("/corrupt/page"), 1, 1),
            "pdftoppm failed: Could not write image to /corrupt/page-1.jpg; exiting"
        );
        assert_eq!(
            render_failure("Permission Error: printing not allowed\n", input, prefix, 1, 1),
            "Could not render PDF: Permission Error: printing not allowed"
        );
        assert_eq!(
            render_failure("I/O Error: reading /invalid-dir/report.pdf\n", Path::new("/invalid-dir/report.pdf"), prefix, 1, 1),
            "pdftoppm failed: I/O Error: reading /invalid-dir/report.pdf"
        );
        assert_eq!(render_failure("", input, prefix, 1, 1), "pdftoppm failed:");
    }

    #[test]
    fn pdfinfo_failures_read_as_the_reference_names_them() {
        assert_eq!(PdfinfoFailure::NonzeroExit(1).describe(), "pdfinfo failed (exit code 1)");
        assert_eq!(PdfinfoFailure::NotFound.describe(), "pdfinfo was not found");
    }
}
