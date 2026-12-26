//! Windows APIの薄いラッパー。unsafe はこのファイルに集める。
//!
//! ドライブやフォルダを開くハンドルは、すべて読み取り専用(または属性照会のみ)。

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use crate::tree::clean;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NO_MORE_FILES, ERROR_PIPE_CONNECTED, FILETIME, GENERIC_READ, HANDLE, HWND, INVALID_HANDLE_VALUE,
    LocalFree, SYSTEMTIME,
};
use windows_sys::Win32::Globalization::{WC_NO_BEST_FIT_CHARS, WideCharToMultiByte};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_NO_RECALL,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileIdBothDirectoryInfo, GetDiskFreeSpaceExW, GetDiskFreeSpaceW,
    GetDriveTypeW, GetFileInformationByHandleEx, GetLogicalDrives, GetVolumeInformationW,
    PIPE_ACCESS_INBOUND, ReadFile, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleOutputCP, GetConsoleProcessList};
use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, FSCTL_GET_NTFS_VOLUME_DATA, IOCTL_STORAGE_QUERY_PROPERTY,
    NTFS_VOLUME_DATA_BUFFER, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
    StorageDeviceSeekPenaltyProperty,
};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetProcessId, INFINITE, OpenProcessToken,
    ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy, WaitForSingleObject,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetSaveFileNameW, OFN_EXPLORER, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MB_ICONWARNING, MB_OK, MessageBoxW, SW_HIDE, SW_SHOWNORMAL,
};

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const DRIVE_FIXED: u32 = 3;

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// 管理者として動いているか。
pub fn is_elevated() -> bool {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut info: TOKEN_ELEVATION = zeroed();
        let mut len = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut info).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && info.TokenIsElevated != 0
    }
}

/// 引数1つを、受け取る側で元どおりに読まれる形に囲む("C:\\" のような末尾の \\ にも対応)。
fn quote_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            // 引用符の直前の \ は2倍にし、さらに引用符自体を \ で逃がす
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes + 1));
                slashes = 0;
            }
            _ => slashes = 0,
        }
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', slashes));
    out.push('"');
    out
}

/// 起動した管理者側のプロセス。
pub struct Process(isize);

impl Process {
    pub fn id(&self) -> u32 {
        unsafe { GetProcessId(self.0 as HANDLE) }
    }
    pub fn wait(&self) {
        unsafe { WaitForSingleObject(self.0 as HANDLE, INFINITE) };
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0 as HANDLE) };
    }
}

/// 自分自身を管理者として起動する(UACの確認が出る)。断られたら None。
pub fn run_elevated(args: &[String], visible: bool) -> Option<Process> {
    let exe = wide(std::env::current_exe().ok()?);
    let args: Vec<String> = args.iter().map(|a| quote_arg(a)).collect();
    let (verb, args) = (wide("runas"), wide(args.join(" ")));
    unsafe {
        let mut i: SHELLEXECUTEINFOW = zeroed();
        i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        i.fMask = SEE_MASK_NOCLOSEPROCESS;
        i.lpVerb = verb.as_ptr();
        i.lpFile = exe.as_ptr();
        i.lpParameters = args.as_ptr();
        i.nShow = if visible { SW_SHOWNORMAL } else { SW_HIDE };
        (ShellExecuteExW(&mut i) != 0 && !i.hProcess.is_null()).then(|| Process(i.hProcess as isize))
    }
}

/// 同じ引数のまま、管理者として画面を開き直す。
pub fn relaunch_elevated() -> bool {
    let mut args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into()).collect();
    // UACが無効なPCでは管理者になれないまま起動するので、起動し直しを繰り返さないように止める
    args.push("--no-elevate".into());
    run_elevated(&args, true).is_some()
}

/// 管理者側から結果を受け取るための、この1回限りの通り道。
pub struct PipeServer {
    pub name: String,
    pipe: File,
}

impl PipeServer {
    pub fn create() -> io::Result<Self> {
        let random = RandomState::new().build_hasher().finish();
        let name = format!("ssd-check-{}-{random:016x}", std::process::id());
        let path = wide(format!(r"\\.\pipe\{name}"));
        // 使えるのは、作った本人・SYSTEM・管理者だけ(何も指定しないと、誰でも接続だけはできてしまう)
        let access = wide("D:P(A;;GA;;;OW)(A;;GA;;;SY)(A;;GA;;;BA)");
        unsafe {
            let mut descriptor = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                access.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let security = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let h = CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                1 << 16,
                0,
                &security,
            );
            let e = io::Error::last_os_error();
            LocalFree(descriptor);
            if h == INVALID_HANDLE_VALUE {
                return Err(e);
            }
            Ok(Self { name, pipe: File::from_raw_handle(h) })
        }
    }

    /// 相手がつながるまで待つ。`client` のプロセス以外がつないできたら断る。
    pub fn accept(self, client: u32) -> io::Result<File> {
        let h = self.pipe.as_raw_handle();
        let ok = unsafe { ConnectNamedPipe(h, null_mut()) };
        let e = io::Error::last_os_error();
        if ok == 0 && e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(e);
        }
        let mut id = 0;
        if unsafe { GetNamedPipeClientProcessId(h, &mut id) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if id == client { Ok(self.pipe) } else { Err(io::ErrorKind::ConnectionRefused.into()) }
    }
}

/// `PipeServer` につなぐ。管理者側で使うので、名前に混ぜ物があれば断る。
pub fn open_pipe(name: &str) -> io::Result<File> {
    if !name.starts_with("ssd-check-") || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    OpenOptions::new()
        .write(true)
        // 相手側に、こちらの管理者権限を借用させない
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(format!(r"\\.\pipe\{name}"))
}

/// 管理者で動く前提の守り。mainの最初、スレッドを作る前に呼ぶ。
pub fn harden() {
    unsafe {
        // 実行中に読み込むDLLも、Windowsのシステムフォルダのものに限る。
        // 起動時に読み込む分は、build.rsのリンカ指定で同じ制限をかけている
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        // 環境変数は普段の権限で書き換えられるのに、管理者側にも引き継がれる。
        // 1つ目はglutinが読むDLLを、2つ目はeframeの動きを、外から変えられてしまう
        std::env::remove_var("GLUTIN_WGL_OPENGL_DLL");
        std::env::remove_var("EFRAME_SCREENSHOT_TO");
    }
}

/// 普段の権限で作られた「別のフォルダへのつなぎ替え」(ジャンクション)をたどらない。
/// 管理者としてファイルを書くとき、違う場所に書かされないように。
pub fn distrust_junctions() {
    let enforce = 1u32;
    unsafe { SetProcessMitigationPolicy(ProcessRedirectionTrustPolicy, (&raw const enforce).cast(), 4) };
}

pub fn has_console() -> bool {
    unsafe { GetConsoleProcessList([0u32; 1].as_mut_ptr(), 1) > 0 }
}

pub fn message_box(title: &str, text: &str) {
    let (title, text) = (wide(title), wide(text));
    unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING) };
}

/// 自分専用の黒い画面が開いていたら閉じる(マニフェストの指定が効かない古いWindows向け)。
pub fn close_own_console() {
    let mut ids = [0u32; 2];
    unsafe {
        if GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 {
            FreeConsole();
        }
    }
}

/// パイプやリダイレクトの先が読める文字コードにする。
/// 日本語WindowsのPowerShellやcmdは、UTF-8でなくコンソールの設定(多くは932)で読む。
pub fn encode_for_pipe(s: &str) -> Vec<u8> {
    encode(s, unsafe { GetConsoleOutputCP() })
}

fn encode(s: &str, cp: u32) -> Vec<u8> {
    const UTF8: u32 = 65001;
    if cp == 0 || cp == UTF8 || s.is_empty() {
        return s.as_bytes().to_vec();
    }
    let from: Vec<u16> = s.encode_utf16().collect();
    let Ok(len) = i32::try_from(from.len()) else { return s.as_bytes().to_vec() };
    // 表せない文字は ? にする。似た文字で代用させると、¥ が区切り文字の \ に化けたりする。
    // この指定が使えない文字コードもあるので、そのときは指定なしでやり直す
    for flags in [WC_NO_BEST_FIT_CHARS, 0] {
        unsafe {
            let need = WideCharToMultiByte(cp, flags, from.as_ptr(), len, null_mut(), 0, null(), null_mut());
            let mut out = vec![0u8; need.max(0) as usize];
            let n = WideCharToMultiByte(cp, flags, from.as_ptr(), len, out.as_mut_ptr(), need, null(), null_mut());
            if n > 0 {
                out.truncate(n as usize);
                return out;
            }
        }
    }
    s.as_bytes().to_vec()
}

/// Windowsフォルダ。管理者で動くので、PATH検索に頼らず絶対パスで使う。
pub fn windows_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return PathBuf::from(r"C:\Windows");
    }
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
}

pub fn fixed_drive_letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    ('A'..='Z')
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, c)| c)
        .filter(|c| unsafe { GetDriveTypeW(wide(format!("{c}:\\")).as_ptr()) } == DRIVE_FIXED)
        .collect()
}

/// (合計, 空き) バイト。
pub fn disk_space(letter: char) -> Option<(u64, u64)> {
    let (mut total, mut free) = (0, 0);
    let root = wide(format!("{letter}:\\"));
    let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), null_mut(), &mut total, &mut free) };
    (ok != 0).then_some((total, free))
}

pub fn cluster_size(letter: char) -> Option<u64> {
    let (mut sectors, mut bytes, mut free, mut total) = (0, 0, 0, 0);
    let root = wide(format!("{letter}:\\"));
    let ok = unsafe {
        GetDiskFreeSpaceW(root.as_ptr(), &mut sectors, &mut bytes, &mut free, &mut total)
    };
    (ok != 0).then_some(sectors as u64 * bytes as u64)
}

/// (ボリューム名, ファイルシステム名)
pub fn volume_info(letter: char) -> Option<(String, String)> {
    let root = wide(format!("{letter}:\\"));
    let (mut label, mut fs) = ([0u16; 64], [0u16; 32]);
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    (ok != 0).then(|| (from_wide(&label).chars().map(clean).collect(), from_wide(&fs)))
}

/// シーク待ちのないドライブ(=SSD)か。判定できなければ None。
pub fn is_ssd(letter: char) -> Option<bool> {
    // アクセス権0 = 属性の問い合わせ専用。管理者でなくても開ける
    let f = OpenOptions::new()
        .access_mode(0)
        .share_mode(SHARE_ALL)
        .open(format!(r"\\.\{letter}:"))
        .ok()?;
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    unsafe {
        let mut d: DEVICE_SEEK_PENALTY_DESCRIPTOR = zeroed();
        let mut len = 0;
        let ok = DeviceIoControl(
            f.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&raw mut d).cast(),
            size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            &mut len,
            null_mut(),
        );
        (ok != 0).then_some(!d.IncursSeekPenalty)
    }
}

/// 読み取り専用で開いたボリューム。複数スレッドから同時に読める。
///
/// NTFSはボリュームを開いて最初に読むとき、未書き込みデータの書き出しを待つ(実測で0.3〜1秒)。
/// スレッドごとに開くとその待ちが本数分かかるので、必ず1つを使い回すこと。
pub struct Volume(File);

impl Volume {
    /// 要管理者。
    pub fn open(letter: char) -> io::Result<Self> {
        OpenOptions::new()
            .access_mode(GENERIC_READ)
            .share_mode(SHARE_ALL)
            // OVERLAPPED: これがないと、同じハンドルへの読み取りが1つずつ順番待ちになる
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED)
            .open(format!(r"\\.\{letter}:"))
            .map(Self)
    }

    /// `buf` がいっぱいになるまで読む。
    /// キャッシュを通さないので、位置・長さ・バッファはセクタ境界に揃えること。
    pub fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.read_at(buf, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n..];
            offset += n as u64;
        }
        Ok(())
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let len = u32::try_from(buf.len()).unwrap_or(1 << 30);
        overlapped(|o, done| unsafe {
            (*o).Anonymous.Anonymous.Offset = offset as u32;
            (*o).Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            let h = self.0.as_raw_handle();
            let ok = ReadFile(h, buf.as_mut_ptr(), len, null_mut(), o);
            finish(h, ok, o, done)
        })
    }

    pub fn ntfs_info(&self) -> io::Result<NtfsInfo> {
        let mut d: NTFS_VOLUME_DATA_BUFFER = unsafe { zeroed() };
        overlapped(|o, done| unsafe {
            let h = self.0.as_raw_handle();
            let ok = DeviceIoControl(
                h,
                FSCTL_GET_NTFS_VOLUME_DATA,
                null(),
                0,
                (&raw mut d).cast(),
                size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
                null_mut(),
                o,
            );
            finish(h, ok, o, done)
        })?;
        let cluster = d.BytesPerCluster as u64;
        Ok(NtfsInfo {
            cluster,
            record: d.BytesPerFileRecordSegment as usize,
            mft_lcn: d.MftStartLcn as u64,
            mft_len: d.MftValidDataLength as u64,
            total_clusters: d.TotalClusters as u64,
        })
    }
}

/// 完了通知用のイベントを用意して、非同期I/Oを1回行う。
fn overlapped(f: impl FnOnce(*mut OVERLAPPED, &mut u32) -> io::Result<usize>) -> io::Result<usize> {
    unsafe {
        let event = CreateEventW(null(), 1, 0, null());
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut o: OVERLAPPED = zeroed();
        o.hEvent = event;
        let r = f(&mut o, &mut 0);
        CloseHandle(event);
        r
    }
}

/// 開始したI/Oの完了を必ず待つ。戻った時点で、OSはもうバッファに触らない。
unsafe fn finish(h: HANDLE, ok: i32, o: *mut OVERLAPPED, done: &mut u32) -> io::Result<usize> {
    unsafe {
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
        }
        if GetOverlappedResult(h, o, done, 1) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(*done as usize)
    }
}

pub struct NtfsInfo {
    pub cluster: u64,
    pub record: usize,
    pub mft_lcn: u64,
    pub mft_len: u64,
    pub total_clusters: u64,
}

/// フォルダを一覧専用で開く。リンク先やクラウド上の実体は追わない(ダウンロードも起きない)。
pub fn open_dir(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(SHARE_ALL)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL,
        )
        .open(path)
}

/// 続きの項目(FILE_ID_BOTH_DIR_INFOの連なり)を `buf` に読む。もう無ければ false。
pub fn read_dir_chunk(dir: &File, buf: &mut [u64]) -> io::Result<bool> {
    let ok = unsafe {
        GetFileInformationByHandleEx(
            dir.as_raw_handle(),
            FileIdBothDirectoryInfo,
            buf.as_mut_ptr().cast(),
            size_of_val(buf) as u32,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(false) } else { Err(e) }
}

/// u64のバッファをバイト列として見る。
pub fn as_bytes(buf: &[u64]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), size_of_val(buf)) }
}

fn local(unix: u32) -> Option<SYSTEMTIME> {
    let ft = (unix as u64 + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    unsafe {
        let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = (zeroed(), zeroed());
        let ok = FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) != 0;
        ok.then_some(local)
    }
}

/// UNIX秒を "2026-12-26T00:05:00Z" 形式(UTC)に。
pub fn utc_iso(unix: u32) -> String {
    let (days, s) = (unix / 86_400, unix % 86_400);
    // 0000-03-01起点の日数から暦を求める(Howard Hinnantの方法)
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + (m <= 2) as u32;
    format!("{y}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// UNIX秒をローカル時刻の "2026/12/26" 形式に。
pub fn local_date(unix: u32) -> String {
    local(unix).map_or("-".into(), |t| format!("{}/{:02}/{:02}", t.wYear, t.wMonth, t.wDay))
}

/// UNIX秒をローカル時刻の "2026/12/26 09:05" 形式に。
pub fn local_time(unix: u32) -> String {
    local(unix).map_or("-".into(), |t| {
        format!("{}/{:02}/{:02} {:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
    })
}

/// クリップボードが書き換わるたびに変わる番号。コピーできたかの確認に使う。
pub fn clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// 呼び出したスレッドで操作中のウィンドウ(ダイアログの親にする)。
pub fn active_window() -> isize {
    unsafe { GetActiveWindow() as isize }
}

/// 「名前を付けて保存」を出す。キャンセルなら None。
/// 閉じるまで戻らないので、画面とは別のスレッドで呼ぶこと。
pub fn save_dialog(owner: isize, title: &str, file_name: &str, kind: &str, ext: &str) -> Option<PathBuf> {
    let title = wide(title);
    let filter = wide(format!("{kind}\0*.{ext}\0"));
    let ext = wide(ext);
    let mut path = [0u16; 4096];
    for (to, from) in path.iter_mut().zip(file_name.encode_utf16()) {
        *to = from;
    }
    unsafe {
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let mut o: OPENFILENAMEW = zeroed();
        o.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        o.hwndOwner = owner as HWND;
        o.lpstrFilter = filter.as_ptr();
        o.lpstrFile = path.as_mut_ptr();
        o.nMaxFile = path.len() as u32;
        o.lpstrTitle = title.as_ptr();
        o.lpstrDefExt = ext.as_ptr();
        // 同名ファイルがあれば確認を出す
        o.Flags = OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR;
        let ok = GetSaveFileNameW(&mut o) != 0;
        if com >= 0 {
            CoUninitialize();
        }
        ok.then(|| PathBuf::from(from_wide(&path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_arguments() {
        assert_eq!(quote_arg("C:"), r#""C:""#);
        assert_eq!(quote_arg(r"C:\"), r#""C:\\""#);
        assert_eq!(quote_arg(r"C:\a b\c"), r#""C:\a b\c""#);
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn encodes_for_japanese_consoles() {
        assert_eq!(encode("写真\\a", 932), b"\x8e\xca\x90^\\a");
        assert_eq!(encode("¥😀", 932), b"???", "\\ に化けない");
        assert_eq!(encode("写", 65001), "写".as_bytes());
        assert_eq!(encode("a", 50220), b"a", "指定を受け付けない文字コード");
    }

    #[test]
    fn formats_utc() {
        assert_eq!(utc_iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_iso(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(utc_iso(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_iso(1_798_329_600), "2026-12-27T00:00:00Z");
    }

    #[test]
    fn pipe_accepts_only_our_names() {
        for bad in [r"..\..\C:\x", "other", r"ssd-check-1\..\x"] {
            assert!(open_pipe(bad).is_err());
        }
        let server = PipeServer::create().unwrap();
        let name = server.name.clone();
        let t = std::thread::spawn(move || {
            use std::io::Write;
            open_pipe(&name).unwrap().write_all(b"hello").unwrap();
        });
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut server.accept(std::process::id()).unwrap(), &mut got).unwrap();
        t.join().unwrap();
        assert_eq!(got, b"hello");

        // 頼んだ相手でなければ、つながっても受け取らない
        let server = PipeServer::create().unwrap();
        let _other = open_pipe(&server.name).unwrap();
        assert!(server.accept(std::process::id() + 4).is_err());
    }

    /// 実際に小さな画面が出る。すぐに自分で閉じる。
    #[test]
    #[ignore = "メッセージの画面が一瞬出る"]
    fn message_box_appears() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};
        let title = format!("ssd-check test {}", std::process::id());
        let t = title.clone();
        let closer = std::thread::spawn(move || {
            for _ in 0..100 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let h = unsafe { FindWindowW(null(), wide(&t).as_ptr()) };
                if !h.is_null() {
                    return unsafe { PostMessageW(h, WM_CLOSE, 0, 0) } != 0;
                }
            }
            false
        });
        message_box(&title, "テスト");
        assert!(closer.join().unwrap());
    }
}
