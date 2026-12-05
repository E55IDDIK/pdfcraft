//! Windows Office rendering in a short-lived PdfCraft helper, outside the GUI process.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use winsafe::{self as w, co, prelude::*};

use super::{CreateError, MAX_PDF, TIMEOUT, native};

const HELPER: &str = "--pdfcraft-office-convert";
const MAX_INPUT: usize = 512 * 1024 * 1024;
pub(super) static HELPER_AVAILABLE: AtomicBool = AtomicBool::new(false);

pub(super) fn convert(name: &str, ext: &str, bytes: &[u8]) -> Result<Vec<u8>, CreateError> {
    // PowerPoint can share its application instance across conversions. Keep our own
    // calls from overlapping while its application-wide automation setting is changed.
    static CONVERSION: Mutex<()> = Mutex::new(());
    let fail = |reason: String| CreateError::Office(format!("{name}: {reason}"));
    if bytes.len() > MAX_INPUT {
        return Err(fail("the Office source exceeds 512 MiB".into()));
    }
    let _serial = CONVERSION.lock().map_err(|_| fail("the Microsoft Office conversion worker stopped unexpectedly".into()))?;
    let work = native::WorkDir::new().map_err(|e| fail(format!("couldn't prepare a temporary folder: {e}")))?;
    let out = work.0.join("out");
    std::fs::create_dir(&out)
        .and_then(|()| std::fs::write(work.0.join(format!("document.{ext}")), bytes))
        .map_err(|e| fail(format!("couldn't stage the document: {e}")))?;
    let exe = std::env::current_exe().map_err(|e| fail(format!("couldn't locate PdfCraft: {e}")))?;
    let mut command = Command::new(exe);
    command.arg(HELPER).arg(&work.0).arg(ext).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(0x0800_0000);
    match native::run_limited(command, TIMEOUT, Some((&out, MAX_PDF))) {
        Ok(native::Run::Exited(status)) if status.success() => {}
        Ok(native::Run::Exited(status)) => {
            let app = if matches!(ext, "doc" | "docx") { "Word" } else { "PowerPoint" };
            let reason = match status.code() {
                Some(2) => "couldn't start; check that the Microsoft Office desktop app is installed and activated",
                Some(3) => "couldn't set safe conversion options",
                _ => "couldn't open or export the document; check whether it is damaged or password-protected",
            };
            return Err(fail(format!("Microsoft {app} {reason}")));
        }
        Ok(native::Run::TimedOut) => return Err(fail(format!("Microsoft Office conversion timed out after {} seconds", TIMEOUT.as_secs()))),
        Ok(native::Run::TooLarge) => return Err(fail("the converted PDF exceeds 512 MiB".into())),
        Err(e) => return Err(fail(format!("couldn't start the Microsoft Office helper: {e}"))),
    }
    use std::io::Read;
    let mut pdf = Vec::new();
    std::fs::File::open(out.join("document.pdf"))
        .and_then(|file| file.take(MAX_PDF + 1).read_to_end(&mut pdf))
        .map_err(|e| fail(format!("couldn't read the converted PDF: {e}")))?;
    if pdf.len() as u64 > MAX_PDF {
        return Err(fail("the converted PDF exceeds 512 MiB".into()));
    }
    if !pdf.starts_with(b"%PDF-") {
        return Err(fail("Microsoft Office didn't produce a valid PDF".into()));
    }
    Ok(pdf)
}

/// Dispatch the private helper before normal desktop or CLI startup.
pub fn run_office_helper() -> Option<u8> {
    let mut args = std::env::args_os().skip(1);
    if !args.next().is_some_and(|arg| arg == HELPER) {
        HELPER_AVAILABLE.store(true, Ordering::Relaxed);
        return None;
    }
    let result = match (args.next(), args.next(), args.next()) {
        (Some(path), Some(ext), None) => match ext.to_str() {
            Some(ext @ ("doc" | "docx" | "ppt" | "pptx")) => {
                let work = Path::new(&path);
                let source = work.join(format!("document.{ext}"));
                let target = work.join("out").join("document.pdf");
                if work.is_absolute() && source.is_file() && !target.exists() {
                    render(&source, &target, matches!(ext, "doc" | "docx"))
                } else {
                    Err(1)
                }
            }
            _ => Err(1),
        },
        _ => Err(1),
    };
    Some(result.err().unwrap_or(0))
}

fn dispatch(value: w::Variant) -> Result<w::IDispatch, u8> {
    match value {
        w::Variant::Dispatch(dispatch) => Ok(dispatch),
        _ => Err(1),
    }
}

fn render(source: &Path, target: &Path, word: bool) -> Result<(), u8> {
    let source = w::Variant::from_str(source.to_str().ok_or(1u8)?);
    let target = w::Variant::from_str(target.to_str().ok_or(1u8)?);
    let _com = w::CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE).map_err(|_| 2u8)?;
    let prog_id = if word { "Word.Application" } else { "PowerPoint.Application" };
    let clsid = w::CLSIDFromProgID(prog_id).map_err(|_| 2u8)?;
    let app = w::CoCreateInstance::<w::IDispatch>(&clsid, None::<&w::IUnknown>, co::CLSCTX::LOCAL_SERVER).map_err(|_| 2u8)?;
    let collection = if word { "Documents" } else { "Presentations" };
    let files = dispatch(app.invoke_get(collection, &[]).map_err(|_| 1u8)?)?;
    let options = if word { Some(dispatch(app.invoke_get("Options", &[]).map_err(|_| 3u8)?).map_err(|_| 3u8)?) } else { None };
    let _links = options.as_ref().map(|options| Setting::set(options, "UpdateLinksAtOpen", &w::Variant::Bool(false))).transpose()?;
    let _print_links = options.as_ref().map(|options| Setting::set(options, "UpdateLinksAtPrint", &w::Variant::Bool(false))).transpose()?;
    let _print_fields = options.as_ref().map(|options| Setting::set(options, "UpdateFieldsAtPrint", &w::Variant::Bool(false))).transpose()?;
    let security = Setting::set(&app, "AutomationSecurity", &w::Variant::I4(3))?; // msoAutomationSecurityForceDisable
    let open = if word {
        // ConfirmConversions=false, ReadOnly=true, AddToRecentFiles=false.
        files.invoke_method("Open", &[&source, &w::Variant::Bool(false), &w::Variant::Bool(true), &w::Variant::Bool(false)])
    } else {
        // ReadOnly=true, Untitled=false, WithWindow=false (MsoTriState).
        files.invoke_method("Open", &[&source, &w::Variant::I4(-1), &w::Variant::I4(0), &w::Variant::I4(0)])
    };
    drop(security);
    let document = dispatch(open.map_err(|_| 1u8)?)?;
    let (saved, closed) = if word {
        let saved = document.invoke_method("ExportAsFixedFormat", &[&target, &w::Variant::I4(17)]); // wdExportFormatPDF
        let closed = document.invoke_method("Close", &[&w::Variant::I4(0)]); // wdDoNotSaveChanges
        (saved, closed)
    } else {
        // This is a private, read-only staging copy, not the user's presentation.
        let saved = document.invoke_method("SaveAs", &[&target, &w::Variant::I4(32)]); // ppSaveAsPDF
        let closed = document.invoke_method("Close", &[]);
        (saved, closed)
    };
    // Close only our staged document. In particular, never Quit a shared PowerPoint server.
    saved.and(closed).map(|_| ()).map_err(|_| 1u8)
}

struct Setting<'a> {
    object: &'a w::IDispatch,
    property: &'static str,
    previous: w::Variant,
}

impl<'a> Setting<'a> {
    fn set(object: &'a w::IDispatch, property: &'static str, value: &w::Variant) -> Result<Self, u8> {
        let previous = object.invoke_get(property, &[]).map_err(|_| 3u8)?;
        object.invoke_put(property, value).map_err(|_| 3u8)?;
        Ok(Self { object, property, previous })
    }
}

impl Drop for Setting<'_> {
    fn drop(&mut self) {
        let _ = self.object.invoke_put(self.property, &self.previous);
    }
}
