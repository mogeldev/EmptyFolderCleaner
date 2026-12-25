#![windows_subsystem = "windows"]
//! Plain Win32 window. Scanning and deleting run on a worker thread that never
//! touches the UI; a timer polls it.

mod folders;

use std::cell::{Cell, RefCell};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// Scan and Cancel use IDOK / IDCANCEL, so Enter and Esc work.
const SCAN: usize = 1;
const CANCEL: usize = 2;
const LABEL: usize = 10;
const EDIT: usize = 11;
const BROWSE: usize = 12;
const ABOUT: usize = 13;
const PROGRESS: usize = 14;
const LIST: usize = 15;
const STATUS: usize = 16;
const SELECT_ALL: usize = 17;
const SELECT_NONE: usize = 18;
const OPEN: usize = 19;
const RECYCLE: usize = 20;
const DELETE: usize = 21;

const MAX_ERRORS_SHOWN: usize = 20;
// Static control style; windows-sys does not export it.
const SS_ENDELLIPSIS: u32 = 0x4000;

enum Outcome {
    Scanned(Vec<PathBuf>),
    Deleted(folders::Report),
}

struct Job {
    thread: JoinHandle<Outcome>,
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicUsize>,
    /// Number of folders to delete; None while scanning.
    total: Option<usize>,
}

thread_local! {
    static WINDOW: Cell<HWND> = const { Cell::new(null_mut()) };
    static JOB: RefCell<Option<Job>> = const { RefCell::new(None) };
    /// Same order as the list rows.
    static RESULTS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    static CLOSE_REQUESTED: Cell<bool> = const { Cell::new(false) };
}

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn scale(v: i32) -> i32 {
    v * unsafe { GetDpiForSystem() } as i32 / 96
}

fn window() -> HWND {
    WINDOW.get()
}

fn item(id: usize) -> HWND {
    unsafe { GetDlgItem(window(), id as i32) }
}

fn send(id: usize, message: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(item(id), message, wparam, lparam) }
}

fn set_text(id: usize, text: &str) {
    unsafe { SetWindowTextW(item(id), wide(text).as_ptr()) };
}

fn start_folder() -> String {
    let mut buffer = vec![0u16; 32768];
    let length = unsafe { GetWindowTextW(item(EDIT), buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16_lossy(&buffer[..length as usize]).trim().to_owned()
}

fn message(title: &str, text: &str, flags: u32) -> i32 {
    unsafe { MessageBoxW(window(), wide(text).as_ptr(), wide(title).as_ptr(), flags) }
}

fn ask(title: &str, text: &str, default_no: bool) -> bool {
    let default = if default_no { MB_DEFBUTTON2 } else { 0 };
    message(title, text, MB_YESNO | MB_ICONWARNING | default) == IDYES
}

fn row_count() -> usize {
    send(LIST, LVM_GETITEMCOUNT, 0, 0) as usize
}

fn is_checked(row: usize) -> bool {
    send(LIST, LVM_GETITEMSTATE, row, LVIS_STATEIMAGEMASK as isize) >> 12 == 2
}

fn set_checked(row: usize, checked: bool) {
    let mut lv: LVITEMW = unsafe { std::mem::zeroed() };
    lv.stateMask = LVIS_STATEIMAGEMASK;
    lv.state = if checked { 2 << 12 } else { 1 << 12 };
    send(LIST, LVM_SETITEMSTATE, row, &lv as *const _ as isize);
}

fn fill_list(paths: Vec<PathBuf>, checked: bool) {
    send(LIST, WM_SETREDRAW, 0, 0);
    send(LIST, LVM_DELETEALLITEMS, 0, 0);
    for (row, path) in paths.iter().enumerate() {
        let mut text = wide(path);
        let mut lv: LVITEMW = unsafe { std::mem::zeroed() };
        lv.mask = LVIF_TEXT;
        lv.iItem = row as i32;
        lv.pszText = text.as_mut_ptr();
        send(LIST, LVM_INSERTITEMW, 0, &lv as *const _ as isize);
        set_checked(row, checked);
    }
    RESULTS.set(paths);
    fit_column();
    send(LIST, WM_SETREDRAW, 1, 0);
    unsafe { InvalidateRect(item(LIST), null(), 1) };
}

/// At least the list width, wider if a path needs it (horizontal scrollbar).
fn fit_column() {
    send(LIST, LVM_SETCOLUMNWIDTH, 0, LVSCW_AUTOSIZE as isize);
    let needed = send(LIST, LVM_GETCOLUMNWIDTH, 0, 0);
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(item(LIST), &mut rect) };
    send(LIST, LVM_SETCOLUMNWIDTH, 0, needed.max(rect.right as isize));
}

fn set_busy(busy: bool) {
    for id in [SCAN, DELETE, BROWSE, EDIT, SELECT_ALL, SELECT_NONE, OPEN, RECYCLE, LIST] {
        unsafe { EnableWindow(item(id), !busy as i32) };
    }
    unsafe {
        EnableWindow(item(CANCEL), busy as i32);
        SetFocus(item(if busy { CANCEL } else { SCAN }));
    }
}

fn set_marquee(on: bool) {
    let progress = item(PROGRESS);
    unsafe {
        let style = GetWindowLongW(progress, GWL_STYLE) as u32;
        let style = if on { style | PBS_MARQUEE } else { style & !PBS_MARQUEE };
        SetWindowLongW(progress, GWL_STYLE, style as i32);
    }
    send(PROGRESS, PBM_SETMARQUEE, on as usize, 0);
    send(PROGRESS, PBM_SETPOS, 0, 0);
}

fn start_job(
    total: Option<usize>,
    work: impl FnOnce(&AtomicBool, &AtomicUsize) -> Outcome + Send + 'static,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicUsize::new(0));
    let (c, d) = (cancel.clone(), done.clone());
    // Large stack: the scan recurses once per folder level.
    let spawned = thread::Builder::new().stack_size(16 << 20).spawn(move || work(&c, &d));
    let Ok(thread) = spawned else {
        set_text(STATUS, "Could not start the worker thread.");
        return;
    };
    JOB.set(Some(Job { thread, cancel, done, total }));
    set_busy(true);
    match total {
        Some(total) => {
            send(PROGRESS, PBM_SETRANGE32, 0, total as isize);
        }
        None => set_marquee(true),
    }
    unsafe { SetTimer(window(), 1, 100, None) };
}

fn scan() {
    let text = start_folder();
    if text.is_empty() {
        message("No folder", "Please select a start folder first.", MB_ICONINFORMATION);
        return;
    }
    // Absolute and normalized: the Recycle Bin needs full paths, and the
    // working directory must not matter between scanning and deleting.
    let Ok(root) = std::path::absolute(&text) else {
        message("Folder not found", &format!("Not a valid path:\n{text}"), MB_ICONWARNING);
        return;
    };
    let root: PathBuf = root.components().collect();
    if !root.is_dir() {
        let text = format!("The folder does not exist:\n{}", root.display());
        message("Folder not found", &text, MB_ICONWARNING);
        return;
    }
    set_text(EDIT, &root.to_string_lossy());
    if let Some(dir) = folders::protected_dir(&root) {
        let text = format!(
            "The start folder is, contains or lies within a drive root or system folder:\n{}\n\n\
             Windows or installed programs sometimes expect empty folders there; \
             deleting them can cause problems.\n\nScan anyway?",
            dir.display()
        );
        if !ask("System area", &text, true) {
            return;
        }
    }
    fill_list(Vec::new(), false);
    set_text(STATUS, "Scanning…");
    start_job(None, move |cancel, _| Outcome::Scanned(folders::scan(&root, cancel)));
}

fn delete() {
    let paths: Vec<PathBuf> = RESULTS.with_borrow(|results| {
        let checked = results.iter().enumerate().filter(|(row, _)| is_checked(*row));
        checked.map(|(_, path)| path.clone()).collect()
    });
    if paths.is_empty() {
        message("Nothing selected", "No folders are checked.", MB_ICONINFORMATION);
        return;
    }
    let recycle = send(RECYCLE, BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
    let target = if recycle { "moved to the Recycle Bin" } else { "permanently deleted" };
    let text = format!("{} empty folder(s) will be {target}.\n\nContinue?", paths.len());
    // For permanent deletion "No" is the default.
    if !ask("Confirm deletion", &text, !recycle) {
        return;
    }
    start_job(Some(paths.len()), move |cancel, done| {
        Outcome::Deleted(folders::delete(&paths, recycle, cancel, done))
    });
}

fn cancel() {
    JOB.with_borrow(|job| {
        if let Some(job) = job {
            job.cancel.store(true, Relaxed);
            let what = if job.total.is_some() { "deletion" } else { "scan" };
            set_text(STATUS, &format!("Cancelling {what}…"));
        }
    });
}

fn poll() {
    let finished = JOB.with_borrow_mut(|job| {
        let running = job.as_ref()?;
        if running.thread.is_finished() {
            return job.take();
        }
        if let (Some(total), false) = (running.total, running.cancel.load(Relaxed)) {
            let done = running.done.load(Relaxed);
            send(PROGRESS, PBM_SETPOS, done, 0);
            set_text(STATUS, &format!("Deleting… {done} of {total}"));
        }
        None
    });
    let Some(job) = finished else { return };
    unsafe { KillTimer(window(), 1) };
    let cancelled = job.cancel.load(Relaxed);
    set_marquee(false);
    set_busy(false);
    match job.thread.join() {
        Err(_) => set_text(STATUS, "The operation failed unexpectedly."),
        Ok(Outcome::Scanned(_)) if cancelled => set_text(STATUS, "Scan cancelled."),
        Ok(Outcome::Scanned(found)) => {
            let status = match found.len() {
                0 => "No empty folders found.".to_owned(),
                n => format!("{n} empty folder(s) found (checked = will be deleted)."),
            };
            fill_list(found, true);
            set_text(STATUS, &status);
        }
        Ok(Outcome::Deleted(report)) => finish_delete(report, cancelled),
    }
    if CLOSE_REQUESTED.get() {
        unsafe { DestroyWindow(window()) };
    }
}

fn finish_delete(report: folders::Report, cancelled: bool) {
    // Keep only entries that still exist.
    let mut remaining = RESULTS.take();
    remaining.retain(|path| path.is_dir());
    fill_list(remaining, false);
    let prefix = if cancelled { "Cancelled – " } else { "" };
    set_text(
        STATUS,
        &format!(
            "{prefix}{} deleted, {} skipped (no longer empty), {} already gone, {} error(s).",
            report.deleted,
            report.skipped,
            report.gone,
            report.errors.len()
        ),
    );
    if !report.errors.is_empty() {
        let mut text = "The following folders could not be deleted:\n".to_owned();
        for error in report.errors.iter().take(MAX_ERRORS_SHOWN) {
            text = text + "\n" + error;
        }
        if report.errors.len() > MAX_ERRORS_SHOWN {
            text += &format!("\n… and {} more", report.errors.len() - MAX_ERRORS_SHOWN);
        }
        message("Not deleted", &text, MB_ICONWARNING);
    }
}

fn open_selected() {
    let row = send(LIST, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
    let path =
        RESULTS.with_borrow(|r| usize::try_from(row).ok().and_then(|row| r.get(row).cloned()));
    if let Some(path) = path.filter(|p| Path::is_dir(p)) {
        let (verb, file) = (wide("explore"), wide(path));
        unsafe {
            ShellExecuteW(window(), verb.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL)
        };
    }
}

fn browse() {
    let mut dialog = rfd::FileDialog::new().set_title("Select start folder");
    let current = start_folder();
    if Path::new(&current).is_dir() {
        dialog = dialog.set_directory(&current);
    }
    // rfd does not take a raw HWND without extra glue, so disable the owner here.
    unsafe { EnableWindow(window(), 0) };
    let picked = dialog.pick_folder();
    unsafe {
        EnableWindow(window(), 1);
        SetForegroundWindow(window());
    }
    if let Some(folder) = picked {
        set_text(EDIT, &folder.to_string_lossy());
    }
}

fn command(id: usize) {
    let busy = JOB.with_borrow(Option::is_some);
    match id {
        CANCEL => cancel(),
        ABOUT => {
            let text = concat!(
                "Empty Folder Cleaner\nVersion ",
                env!("CARGO_PKG_VERSION"),
                "\n\nby mogeldev"
            );
            message("About", text, MB_ICONINFORMATION);
        }
        _ if busy => {}
        SCAN => scan(),
        BROWSE => browse(),
        DELETE => delete(),
        OPEN => open_selected(),
        SELECT_ALL | SELECT_NONE => {
            (0..row_count()).for_each(|row| set_checked(row, id == SELECT_ALL))
        }
        _ => {}
    }
}

fn create_controls(hwnd: HWND) {
    WINDOW.set(hwnd);
    let mut metrics: NONCLIENTMETRICSW = unsafe { std::mem::zeroed() };
    metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
    unsafe {
        SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            &mut metrics as *mut _ as _,
            0,
        )
    };
    let font = unsafe { CreateFontIndirectW(&metrics.lfMessageFont) };
    metrics.lfMessageFont.lfWeight = FW_BOLD as i32;
    let bold = unsafe { CreateFontIndirectW(&metrics.lfMessageFont) };

    let button = BS_PUSHBUTTON as u32 | WS_TABSTOP;
    let list = LVS_REPORT | LVS_NOCOLUMNHEADER | LVS_SINGLESEL | LVS_SHOWSELALWAYS | WS_TABSTOP;
    let edit = ES_AUTOHSCROLL as u32 | WS_TABSTOP;
    let check = BS_AUTOCHECKBOX as u32 | WS_TABSTOP;
    // Creation order is the tab order.
    let controls: [(usize, &str, &str, u32, u32); 14] = [
        (LABEL, "STATIC", "Start folder:", 0, 0),
        (EDIT, "EDIT", "", edit, WS_EX_CLIENTEDGE),
        (BROWSE, "BUTTON", "Browse…", button, 0),
        (ABOUT, "BUTTON", "About…", button, 0),
        (PROGRESS, "msctls_progress32", "", 0, 0),
        (LIST, "SysListView32", "", list, WS_EX_CLIENTEDGE),
        (STATUS, "STATIC", "Please choose a start folder.", SS_ENDELLIPSIS, 0),
        (SCAN, "BUTTON", "Scan", BS_DEFPUSHBUTTON as u32 | WS_TABSTOP, 0),
        (CANCEL, "BUTTON", "Cancel", button, 0),
        (SELECT_ALL, "BUTTON", "Select all", button, 0),
        (SELECT_NONE, "BUTTON", "Select none", button, 0),
        (OPEN, "BUTTON", "Open", button, 0),
        (RECYCLE, "BUTTON", "Move to Recycle Bin", check, 0),
        (DELETE, "BUTTON", "Delete checked", button, 0),
    ];
    for (id, class, text, style, ex_style) in controls {
        unsafe {
            let control = CreateWindowExW(
                ex_style,
                wide(class).as_ptr(),
                wide(text).as_ptr(),
                style | WS_CHILD | WS_VISIBLE,
                0,
                0,
                0,
                0,
                hwnd,
                id as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            let font = if id == DELETE { bold } else { font };
            SendMessageW(control, WM_SETFONT, font as usize, 1);
        }
    }
    let extended = LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
    send(LIST, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as isize);
    let column: LVCOLUMNW = unsafe { std::mem::zeroed() };
    send(LIST, LVM_INSERTCOLUMNW, 0, &column as *const _ as isize);
    send(RECYCLE, BM_SETCHECK, BST_CHECKED as usize, 0);
    unsafe { EnableWindow(item(CANCEL), 0) };
}

/// Positions in 96-DPI units; `w` and `h` are the client size in the same units.
fn layout(w: i32, h: i32) {
    let places = [
        (LABEL, 12, 19, 72, 18),
        (EDIT, 86, 15, w - 264, 24),
        (BROWSE, w - 170, 14, 90, 26),
        (ABOUT, w - 74, 14, 62, 26),
        (PROGRESS, 12, 48, w - 24, 16),
        (LIST, 0, 76, w, h - 162),
        (STATUS, 12, h - 76, w - 180, 18),
        (SCAN, 12, h - 52, 80, 28),
        (CANCEL, 100, h - 52, 80, 28),
        (SELECT_ALL, 188, h - 52, 95, 28),
        (SELECT_NONE, 291, h - 52, 100, 28),
        (OPEN, 399, h - 52, 80, 28),
        (RECYCLE, w - 156, h - 78, 144, 22),
        (DELETE, w - 140, h - 53, 128, 30),
    ];
    for (id, x, y, width, height) in places {
        unsafe { MoveWindow(item(id), scale(x), scale(y), scale(width), scale(height), 1) };
    }
    fit_column();
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => create_controls(hwnd),
        WM_SIZE => {
            let unscale = |v: isize| (v as i32 & 0xFFFF) * 96 / GetDpiForSystem() as i32;
            layout(unscale(lparam), unscale(lparam >> 16));
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT { x: scale(836), y: scale(480) };
        }
        WM_COMMAND if (wparam >> 16) as u32 == BN_CLICKED => command(wparam & 0xFFFF),
        WM_NOTIFY => {
            let header = &*(lparam as *const NMHDR);
            if header.idFrom == LIST && header.code == NM_DBLCLK {
                command(OPEN);
            }
        }
        WM_TIMER => poll(),
        WM_SETCURSOR
            if JOB.with_borrow(Option::is_some) && lparam as u32 & 0xFFFF == HTCLIENT =>
        {
            // Arrow with hourglass: busy, but "Cancel" stays usable.
            SetCursor(LoadCursorW(null_mut(), IDC_APPSTARTING));
            return 1;
        }
        WM_CLOSE => {
            // A running deletion is cancelled first; poll() then closes.
            if JOB.with_borrow(|job| job.as_ref().is_some_and(|j| j.total.is_some())) {
                CLOSE_REQUESTED.set(true);
                cancel();
            } else {
                DestroyWindow(hwnd);
            }
        }
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
    }
    0
}

fn main() {
    unsafe {
        let classes = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&classes);

        let class = wide("EmptyFolderCleaner");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(window_proc);
        wc.hInstance = GetModuleHandleW(null());
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        wc.hbrBackground = (COLOR_BTNFACE + 1) as HBRUSH;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);

        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let mut rect = RECT { left: 0, top: 0, right: scale(860), bottom: scale(580) };
        AdjustWindowRectEx(&mut rect, style, 0, 0);
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        let x = (GetSystemMetrics(SM_CXSCREEN) - width).max(0) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - height).max(0) / 2;
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("Empty Folder Cleaner").as_ptr(),
            style,
            x,
            y,
            width,
            height,
            null_mut(),
            null_mut(),
            wc.hInstance,
            null(),
        );
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetFocus(item(EDIT));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
