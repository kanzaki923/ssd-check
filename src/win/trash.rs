//! ごみ箱へ移すためのWindows APIと、その前後で「本当にそのファイルか」を確かめる道具。
//!
//! 完全に消すための呼び出しは、ここにも他のどこにもない。

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};

use super::*;
use windows_sys::Win32::Foundation::{E_ABORT, E_NOINTERFACE, LPARAM, LRESULT, S_OK, WPARAM};
use windows_sys::Win32::Security::{EqualSid, TOKEN_USER, TokenUser};
use windows_sys::Win32::Storage::CloudFilters::{CF_SYNC_ROOT_BASIC_INFO, CF_SYNC_ROOT_INFO_BASIC, CfGetSyncRootInfoByPath};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_WRITE_DATA, FileIdInfo, FileStreamInfo, GetFinalPathNameByHandleW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
};
use windows_sys::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::Shell::{
    FOF_ALLOWUNDO, FOF_NO_CONNECTED_ELEMENTS, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_NORECURSION, FOF_SILENT, FOF_WANTNUKEWARNING,
    FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData,
    FOLDERID_LocalAppDataLow, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Profile, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
    FOLDERID_ProgramFilesX86, FOLDERID_Public, FOLDERID_RoamingAppData, FOLDERID_UserProfiles, FOLDERID_Videos, FOLDERID_Windows, FileOperation,
    SHCreateItemFromParsingName, SHGetKnownFolderPath, SHQUERYRBINFO, SHQueryRecycleBinW, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CBT_CREATEWNDW, CallNextHookEx, GetShellWindow, GetWindowThreadProcessId, HCBT_CREATEWND, HHOOK, SetWindowsHookExW, UnhookWindowsHookEx, WH_CBT,
};

type Raw = *mut core::ffi::c_void;

/// ほかのアプリが開いていないか。誰とも共有しない開き方ができれば、誰も使っていない。
pub fn unused(path: &str) -> io::Result<()> {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut tries = 0;
    loop {
        match open(path, 0, 0) {
            // ウイルス対策ソフトなどが一瞬開いているだけのことがあるので、少し待ってみる
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) && tries < 8 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
            r => return r.map(drop),
        }
    }
}

/// 動いている最中のプログラムや、その部品でないか。動いている間は、書き込みのために開くことだけができない。
/// 開けるかどうかを見るだけで、何も書かない。
pub fn not_running(path: &str) -> io::Result<()> {
    OpenOptions::new().access_mode(FILE_WRITE_DATA).share_mode(SHARE_ALL).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path).map(drop)
}

/// 残すファイルを開く。閉じるまで、誰も書き換えたり、動かしたり、消したりできない。
pub fn hold_kept(path: &str, direct: bool) -> io::Result<File> {
    open(path, FILE_SHARE_READ, if direct { FILE_FLAG_NO_BUFFERING } else { FILE_FLAG_SEQUENTIAL_SCAN })
}

/// 片づけるファイルを開く。閉じるまで、誰も書き換えられない(ごみ箱へ移すことだけはできる)。
pub fn hold_extra(path: &str, direct: bool) -> io::Result<File> {
    open(path, FILE_SHARE_READ | FILE_SHARE_DELETE, if direct { FILE_FLAG_NO_BUFFERING } else { FILE_FLAG_SEQUENTIAL_SCAN })
}

/// 片づけるフォルダを開く。今どこにあるかを見るためだけのもので、ほかの動きは邪魔しない。
pub fn hold_folder(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// リンクならリンクそのものを開く。クラウドにしかないものを取り寄せさせない。
fn open(path: &str, share: u32, hint: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(GENERIC_READ)
        .share_mode(share)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL | hint)
        .open(path)
}

/// 実体の番号。名前が違っても、これが同じなら同じファイル。
pub fn identity(f: &File) -> io::Result<(u64, [u8; 16])> {
    unsafe {
        let mut i: FILE_ID_INFO = zeroed();
        if GetFileInformationByHandleEx(f.as_raw_handle(), FileIdInfo, (&raw mut i).cast(), size_of::<FILE_ID_INFO>() as u32) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((i.VolumeSerialNumber, i.FileId.Identifier))
    }
}

/// 開いているファイルが、いま実際にある場所(\\?\ 形式)。途中のリンクはたどった先になる。
pub fn whereabouts(f: &File) -> io::Result<String> {
    let mut buf = vec![0u16; 1024];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        match n {
            0 => return Err(io::Error::last_os_error()),
            n if n < buf.len() => return Ok(String::from_utf16_lossy(&buf[..n])),
            n => buf.resize(n + 1, 0),
        }
    }
}

/// 中身とは別の情報(代替データストリーム)がついているか。中身をくらべても、この違いは分からない。
/// ダウンロードしたものにつく印だけは、なくなっても困らないので数えない。
pub fn has_attachments(f: &File) -> io::Result<bool> {
    const ERROR_HANDLE_EOF: i32 = 38;
    const ERROR_MORE_DATA: i32 = 234;
    let mut buf = vec![0u64; 1024];
    let size = (buf.len() * 8) as u32;
    if unsafe { GetFileInformationByHandleEx(f.as_raw_handle(), FileStreamInfo, buf.as_mut_ptr().cast(), size) } == 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(ERROR_HANDLE_EOF) => Ok(false),
            Some(ERROR_MORE_DATA) => Ok(true),
            _ => Err(e),
        };
    }
    let bytes = buf.iter().flat_map(|v| v.to_ne_bytes()).collect::<Vec<u8>>();
    let number = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_ne_bytes(b.try_into().unwrap()) as usize);
    let mut at = 0;
    loop {
        // 次までの距離(4) 名前の長さ(4) 大きさ(8) 割り当て(8) 名前
        let (Some(next), Some(len)) = (number(at), number(at + 4)) else { return Ok(true) };
        let Some(name) = bytes.get(at + 24..at + 24 + len) else { return Ok(true) };
        let name = String::from_utf16_lossy(&name.chunks_exact(2).map(|c| u16::from_ne_bytes([c[0], c[1]])).collect::<Vec<_>>());
        if name != "::$DATA" && !name.eq_ignore_ascii_case(":Zone.Identifier:$DATA") {
            return Ok(true);
        }
        if next == 0 {
            return Ok(false);
        }
        at += next;
    }
}

/// OneDriveなどと同期しているフォルダの中か。ここで消すと、ほかの端末からも消えてしまう。
pub fn is_synced(path: &str) -> bool {
    let mut info: CF_SYNC_ROOT_BASIC_INFO = unsafe { zeroed() };
    let size = size_of::<CF_SYNC_ROOT_BASIC_INFO>() as u32;
    unsafe { CfGetSyncRootInfoByPath(wide(path).as_ptr(), CF_SYNC_ROOT_INFO_BASIC, (&raw mut info).cast(), size, null_mut()) >= 0 }
}

/// Windowsが使い道を決めているフォルダ。
pub struct KnownFolders {
    pub profile: String,
    /// 全員のユーザーフォルダが並ぶ場所。
    pub users: String,
    pub public: Option<String>,
    /// 中のものも含めて、Windowsやアプリのもの。
    pub system: Vec<String>,
    /// 「ドキュメント」など。中のものは人のものだが、フォルダ自体は消してはいけない。
    pub personal: Vec<String>,
}

/// 大事な場所が分からなければ None。
pub fn known_folders() -> Option<KnownFolders> {
    let all = |ids: &[GUID]| ids.iter().filter_map(known_folder).collect::<Vec<_>>();
    let must = [FOLDERID_Windows, FOLDERID_ProgramFiles, FOLDERID_ProgramData, FOLDERID_LocalAppData, FOLDERID_RoamingAppData];
    let mut system = all(&must);
    if system.len() != must.len() {
        return None;
    }
    system.extend(all(&[FOLDERID_ProgramFilesX86, FOLDERID_LocalAppDataLow]));
    Some(KnownFolders {
        profile: known_folder(&FOLDERID_Profile)?,
        users: known_folder(&FOLDERID_UserProfiles)?,
        public: known_folder(&FOLDERID_Public),
        system,
        personal: all(&[FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures, FOLDERID_Music, FOLDERID_Videos]),
    })
}

fn known_folder(id: &GUID) -> Option<String> {
    unsafe {
        let mut p = null_mut();
        let r = SHGetKnownFolderPath(id, 0, null_mut(), &mut p);
        let path = (r >= 0 && !p.is_null()).then(|| text(p));
        CoTaskMemFree(p.cast());
        path.filter(|p| !p.is_empty())
    }
}

unsafe fn text(p: *const u16) -> String {
    unsafe {
        let len = (0..).take_while(|&i| *p.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

/// `path` のあるドライブのごみ箱に、古いものを押し出さずに入る量。`path` は C:\ などから始まる形。
pub fn room(path: &str) -> Result<(String, u64), &'static str> {
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket";
    const POLICY: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
    let (mut mount, mut volume) = ([0u16; 300], [0u16; 60]);
    let fixed = unsafe {
        GetVolumePathNameW(wide(path).as_ptr(), mount.as_mut_ptr(), mount.len() as u32) != 0
            && GetVolumeNameForVolumeMountPointW(mount.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) != 0
            && GetDriveTypeW(volume.as_ptr()) == DRIVE_FIXED
    };
    if !fixed {
        return Err("ごみ箱のないドライブです（外付けやネットワークなど）");
    }
    // フォルダに割り当てたドライブでは、場所の名前から「Windowsの場所」などを見分けられない
    if from_wide(&mount).len() != 3 {
        return Err("フォルダに割り当てたドライブなので、大事な場所を見分けられません");
    }
    let mut format = [0u16; 32];
    let known = unsafe { GetVolumeInformationW(mount.as_ptr(), null_mut(), 0, null_mut(), null_mut(), null_mut(), format.as_mut_ptr(), format.len() as u32) };
    if known == 0 || from_wide(&format) != "NTFS" {
        return Err("NTFSではないドライブです（確かめに使う仕組みがそろっていません）");
    }
    let volume = from_wide(&volume);
    let guid = volume.trim_start_matches(r"\\?\Volume").trim_end_matches('\\');
    let own = format!(r"{KEY}\Volume\{guid}");
    let off = |root, key: &str, name| number(root, key, name).is_some_and(|v| v != 0);
    if off(HKEY_CURRENT_USER, &own, "NukeOnDelete")
        || off(HKEY_CURRENT_USER, KEY, "NukeOnDelete")
        || [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].iter().any(|&k| off(k, POLICY, "NoRecycleFiles"))
    {
        return Err("ごみ箱を使わずにすぐ消す設定になっています");
    }
    let Some(limit) = number(HKEY_CURRENT_USER, &own, "MaxCapacity") else {
        return Err("このドライブのごみ箱の大きさを確かめられません（ごみ箱のプロパティを一度開くと直ることがあります）");
    };
    let mut q: SHQUERYRBINFO = unsafe { zeroed() };
    q.cbSize = size_of::<SHQUERYRBINFO>() as u32;
    if unsafe { SHQueryRecycleBinW(mount.as_ptr(), &mut q) } < 0 {
        return Err("ごみ箱の中を確かめられません");
    }
    Ok((volume, ((limit as u64) << 20).saturating_sub(q.i64Size.max(0) as u64)))
}

fn number(root: HKEY, key: &str, name: &str) -> Option<u32> {
    let (mut v, mut len) = (0u32, 4u32);
    let r = unsafe {
        RegGetValueW(root, wide(key).as_ptr(), wide(name).as_ptr(), RRF_RT_REG_DWORD, null_mut(), (&raw mut v).cast(), &mut len)
    };
    (r == 0).then_some(v)
}

/// 画面を使っている本人として動いているか。別の管理者の名前で動いていると、
/// その管理者のごみ箱に入ってしまい、本人からは見えなくなる。
pub fn is_same_user() -> bool {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetShellWindow(), &mut pid);
        let shell = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if shell.is_null() {
            return false;
        }
        let mut token = null_mut();
        let opened = OpenProcessToken(shell, TOKEN_QUERY, &mut token) != 0;
        CloseHandle(shell);
        if !opened {
            return false;
        }
        // いまのスレッドの権限を指す、決まった値(GetCurrentThreadEffectiveToken)。閉じなくてよい
        let own = -6isize as HANDLE;
        let (a, b) = (user_of(token), user_of(own));
        CloseHandle(token);
        let sid = |v: &Vec<u64>| (*v.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        matches!((a, b), (Some(a), Some(b)) if EqualSid(sid(&a), sid(&b)) != 0)
    }
}

unsafe fn user_of(token: HANDLE) -> Option<Vec<u64>> {
    let mut buf = vec![0u64; 32];
    let mut len = 0;
    let ok = unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) };
    (ok != 0).then_some(buf)
}

/// ごみ箱への入り口。使うスレッドで1つ作る。
pub struct Trash(bool);

impl Trash {
    pub fn new() -> Self {
        Self(unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) } >= 0)
    }

    /// ファイルか空のフォルダを1つ、ごみ箱へ移す。ごみ箱に入れられないなら、何もせずにエラーを返す。
    /// `path` は C:\ などから始まる形。
    pub fn put(&self, path: &str) -> io::Result<()> {
        // IFileOperation, IShellItem
        const OPERATION: GUID = GUID::from_u128(0x947aab5f_0a5c_4c13_b4d6_4bf7836fc9f8);
        const ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
        type SetFlags = unsafe extern "system" fn(Raw, u32) -> i32;
        type DeleteItem = unsafe extern "system" fn(Raw, Raw, Raw) -> i32;
        type Perform = unsafe extern "system" fn(Raw) -> i32;
        type Aborted = unsafe extern "system" fn(Raw, *mut i32) -> i32;
        // 確認やエラーの画面は出さない。ごみ箱に入らないものを消そうとしたら止める。
        // NO_CONNECTED_ELEMENTS がないと、page.htm と一緒に page_files フォルダまで消える
        const FLAGS: u32 = FOF_ALLOWUNDO
            | FOF_NOCONFIRMATION
            | FOF_SILENT
            | FOF_NOERRORUI
            | FOF_NORECURSION
            | FOF_NO_CONNECTED_ELEMENTS
            | FOF_WANTNUKEWARNING
            | FOFX_RECYCLEONDELETE
            | FOFX_EARLYFAILURE;
        let ok = |r: i32| if r < 0 { Err(io::Error::from_raw_os_error(r)) } else { Ok(()) };
        unsafe {
            let mut p = null_mut();
            ok(SHCreateItemFromParsingName(wide(path).as_ptr(), null_mut(), &ITEM, &mut p))?;
            let item = Com(p);
            if item_path(item.0).as_deref() != Some(path) {
                return Err(io::Error::other("Windowsが別の場所として読み取りました"));
            }
            let mut p = null_mut();
            ok(CoCreateInstance(&FileOperation, null_mut(), CLSCTX_INPROC_SERVER, &OPERATION, &mut p))?;
            let op = Com(p);
            ok(op.method::<SetFlags>(5)(op.0, FLAGS))?;
            let seen = Arc::new(Seen::default());
            let watcher = Watcher::new(path, seen.clone());
            ok(op.method::<DeleteItem>(18)(op.0, item.0, watcher.0))?;
            let quiet = NoDialogs::new()?;
            let done = op.method::<Perform>(21)(op.0);
            let asked = quiet.end();
            let mut aborted = 0;
            op.method::<Aborted>(22)(op.0, &mut aborted);
            if asked || seen.refused.load(SeqCst) {
                return Err(io::Error::other("ごみ箱に入れられません"));
            }
            ok(done)?;
            if aborted != 0 || !seen.recycled.load(SeqCst) {
                return Err(io::Error::other("ごみ箱へ移せませんでした"));
            }
            Ok(())
        }
    }
}

impl Drop for Trash {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

thread_local! {
    /// 確認の画面が出ようとしたか。
    static ASKED: Cell<bool> = const { Cell::new(false) };
}

/// このスレッドに、確認の画面を出させない。
///
/// ごみ箱に入らないものを消そうとすると、Windowsは「完全に削除しますか?」と聞いてくる。
/// 「はい」を押すだけで本当に消えてしまうので、画面が作られるところで断る。断ると、消す作業ごと中止になる。
/// (黙って消す設定もあるが、確かめたところ、何も聞かずに完全に消した)
struct NoDialogs(HHOOK);

impl NoDialogs {
    fn new() -> io::Result<Self> {
        unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe {
                if code == HCBT_CREATEWND as i32 {
                    let class = (*(*(l as *const CBT_CREATEWNDW)).lpcs).lpszClass;
                    // 確認の画面の種類「#32770」は、名前か番号のどちらかで渡ってくる
                    if class as usize == 0x8002 || (class as usize > 0xffff && text(class) == "#32770") {
                        ASKED.set(true);
                        return 1;
                    }
                }
                CallNextHookEx(null_mut(), code, w, l)
            }
        }
        ASKED.set(false);
        let h = unsafe { SetWindowsHookExW(WH_CBT, Some(hook), null_mut(), GetCurrentThreadId()) };
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(h)) }
    }

    /// 終わりにする。画面が出ようとしていたら true。
    fn end(self) -> bool {
        ASKED.get()
    }
}

impl Drop for NoDialogs {
    fn drop(&mut self) {
        unsafe { UnhookWindowsHookEx(self.0) };
    }
}

unsafe fn item_path(item: Raw) -> Option<String> {
    type GetDisplayName = unsafe extern "system" fn(Raw, i32, *mut *mut u16) -> i32;
    unsafe {
        if item.is_null() {
            return None;
        }
        let mut name = null_mut();
        let get = std::mem::transmute_copy::<usize, GetDisplayName>(&*(*item.cast::<*const usize>()).add(5));
        if get(item, SIGDN_FILESYSPATH, &mut name) < 0 {
            return None;
        }
        let path = text(name);
        CoTaskMemFree(name.cast());
        Some(path)
    }
}

#[derive(Default)]
struct Seen {
    refused: AtomicBool,
    recycled: AtomicBool,
}

/// 消す作業の見張り(IFileOperationProgressSink)。頼んだ1つをごみ箱へ移す以外の動きは、始まる前に断る。
#[repr(C)]
struct Watcher {
    table: *const [usize; 19],
    refs: AtomicU32,
    path: String,
    asked: Cell<bool>,
    seen: Arc<Seen>,
}

impl Watcher {
    fn new(path: &str, seen: Arc<Seen>) -> Com {
        let w = Self { table: &TABLE.0, refs: AtomicU32::new(1), path: path.to_owned(), asked: Cell::new(false), seen };
        Com(Box::into_raw(Box::new(w)).cast())
    }
}

struct Table([usize; 19]);

/// 順番は、Windowsの定義(ShObjIdl_core.h)に合わせること。
static TABLE: std::sync::LazyLock<Table> = std::sync::LazyLock::new(|| {
    type A = usize;
    unsafe extern "system" fn query(this: Raw, id: *const GUID, out: *mut Raw) -> i32 {
        const SINK: u128 = 0x04b0f1a7_9490_44bc_96e1_4296a31252e2;
        const UNKNOWN: u128 = 0x00000000_0000_0000_c000_000000000046;
        unsafe {
            let same = |v: u128| {
                let (a, b) = (&*id, GUID::from_u128(v));
                (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
            };
            if same(SINK) || same(UNKNOWN) {
                add_ref(this);
                *out = this;
                S_OK
            } else {
                *out = null_mut();
                E_NOINTERFACE
            }
        }
    }
    unsafe extern "system" fn add_ref(this: Raw) -> u32 {
        unsafe { (*this.cast::<Watcher>()).refs.fetch_add(1, SeqCst) + 1 }
    }
    unsafe extern "system" fn release(this: Raw) -> u32 {
        unsafe {
            let left = (*this.cast::<Watcher>()).refs.fetch_sub(1, SeqCst) - 1;
            if left == 0 {
                drop(Box::from_raw(this.cast::<Watcher>()));
            }
            left
        }
    }
    unsafe extern "system" fn before_delete(this: Raw, flags: u32, item: Raw) -> i32 {
        unsafe {
            let w = &*this.cast::<Watcher>();
            let to_bin = flags & TSF_DELETE_RECYCLE_IF_POSSIBLE as u32 != 0;
            if to_bin && !w.asked.replace(true) && item_path(item).as_deref() == Some(&w.path) {
                return S_OK;
            }
            w.seen.refused.store(true, SeqCst);
            E_ABORT
        }
    }
    unsafe extern "system" fn after_delete(this: Raw, _: u32, _: Raw, result: i32, recycled: Raw) -> i32 {
        let w = unsafe { &*this.cast::<Watcher>() };
        w.seen.recycled.store(result >= 0 && !recycled.is_null(), SeqCst);
        S_OK
    }
    unsafe extern "system" fn fine(_: Raw) -> i32 {
        S_OK
    }
    /// 名前の変更、移動、コピー、新規作成。どれも頼んでいない。
    unsafe extern "system" fn refuse(this: Raw) -> i32 {
        let w = unsafe { &*this.cast::<Watcher>() };
        w.seen.refused.store(true, SeqCst);
        E_ABORT
    }
    // 64ビットのWindowsでは、使わない引数は受け取らなくてよい(片づけるのは呼んだ側)
    let (ok, no) = (fine as *const () as A, refuse as *const () as A);
    Table([
        query as *const () as A, add_ref as *const () as A, release as *const () as A,
        ok, ok, // Start, Finish
        no, ok, no, ok, no, ok, // Rename, Move, Copy の前後
        before_delete as *const () as A, after_delete as *const () as A,
        no, ok, // New の前後
        ok, ok, ok, ok, // UpdateProgress, ResetTimer, PauseTimer, ResumeTimer
    ])
});

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::folder::tests::Temp;

    fn plain(t: &Temp, name: &str) -> String {
        std::fs::canonicalize(&t.0).unwrap().join(name).display().to_string().trim_start_matches(r"\\?\").to_owned()
    }

    /// テストで入れたものを、ごみ箱から取り除く。`place` は自分が開いていたファイルの行き先。
    pub fn clean_up(place: &str) {
        let name = place.rsplit('\\').next().unwrap();
        assert!(place.to_lowercase().contains(r"\$recycle.bin\") && name.starts_with("$R"), "{place}");
        if std::path::Path::new(place).is_dir() {
            std::fs::remove_dir_all(place).unwrap();
        } else {
            std::fs::remove_file(place).unwrap();
        }
        let _ = std::fs::remove_file(place.replace(name, &name.replacen("$R", "$I", 1)));
    }

    #[test]
    fn tells_files_apart() {
        let t = Temp::new("identity");
        t.put("a", "same");
        t.put("b", "same");
        std::fs::hard_link(t.0.join("a"), t.0.join("a2")).unwrap();
        let open = |n: &str| hold_extra(&plain(&t, n), false).unwrap();
        let id = |n: &str| identity(&open(n)).unwrap();
        assert_eq!(id("a"), id("a2"));
        assert_ne!(id("a"), id("b"));
        assert_eq!(whereabouts(&open("b")).unwrap(), format!(r"\\?\{}", plain(&t, "b")));
    }

    #[test]
    fn held_files_cannot_change() {
        let t = Temp::new("hold");
        let (a, b) = (t.put("a", "1"), t.put("b", "2"));
        let path = |n| plain(&t, n);
        let (ka, kb) = (hold_kept(&path("a"), false).unwrap(), hold_extra(&path("b"), false).unwrap());
        assert!(std::fs::write(&a, "x").is_err() && std::fs::remove_file(&a).is_err() && std::fs::rename(&a, t.0.join("z")).is_err());
        assert!(std::fs::write(&b, "x").is_err());
        assert!(unused(&path("b")).is_err(), "誰かが開いていれば分かる");
        drop((ka, kb));
        assert!(unused(&path("b")).is_ok());
    }

    #[test]
    fn notices_attachments() {
        let t = Temp::new("streams");
        let has = |n: &str| has_attachments(&hold_extra(&plain(&t, n), false).unwrap()).unwrap();
        t.put("doc", "body");
        t.put("empty", "");
        assert!(!has("doc") && !has("empty"));
        std::fs::write(t.0.join("doc:Zone.Identifier"), "[ZoneTransfer]").unwrap();
        assert!(!has("doc"), "ダウンロードの印だけなら、ないのと同じ");
        std::fs::write(t.0.join("doc:memo"), "大事なメモ").unwrap();
        assert!(has("doc"));
        for k in 0..200 {
            std::fs::write(t.0.join(format!("empty:{k:050}")), "x").unwrap();
        }
        assert!(has("empty"), "多すぎて読みきれなくても、あると分かる");
    }

    #[test]
    #[ignore = "ごみ箱に一瞬だけ物が入る"]
    fn puts_an_empty_folder_in_the_bin() {
        let t = Temp::new("bin-folder");
        std::fs::create_dir_all(t.0.join("空/中/奥")).unwrap();
        std::fs::create_dir_all(t.0.join("空/隣")).unwrap();
        t.put("空の隣.txt", "x");
        let path = plain(&t, "空");
        let held = hold_folder(&path).unwrap();
        let start = std::time::Instant::now();
        Trash::new().put(&path).unwrap();
        let place = whereabouts(&held).unwrap();
        eprintln!("{:?}", start.elapsed());
        assert!(!t.0.join("空").exists() && t.0.join("空の隣.txt").exists());
        drop(held);
        assert!(std::path::Path::new(&place).join("中").join("奥").is_dir(), "中の空フォルダも、戻せる形で入っている");
        clean_up(&place);
    }

    #[test]
    fn finds_special_folders() {
        let k = known_folders().unwrap();
        assert!(k.system.iter().any(|p| p.to_lowercase().ends_with(r":\windows")), "{:?}", k.system);
        assert!(k.system.len() >= 5 && !k.personal.is_empty() && std::path::Path::new(&k.profile).is_dir());
    }

    #[test]
    #[ignore = "ごみ箱に一瞬だけ物が入る"]
    fn puts_one_file_in_the_bin() {
        let t = Temp::new("bin");
        // page.htm と page_files は、Windowsが「つながったもの」として一緒に扱う組み合わせ
        t.put("page.htm", "page");
        t.put("page_files/pic.txt", "pic");
        let path = plain(&t, "page.htm");
        let held = hold_extra(&path, false).unwrap();
        let trash = Trash::new();
        let start = std::time::Instant::now();
        trash.put(&path).unwrap();
        let place = whereabouts(&held).unwrap();
        eprintln!("{:?} -> {}", start.elapsed(), place.len());
        assert!(!t.0.join("page.htm").exists() && t.0.join("page_files/pic.txt").exists(), "一緒に消えていない");
        drop(held);
        assert_eq!(std::fs::read_to_string(&place).unwrap(), "page");
        clean_up(&place);
        assert!(trash.put(&path).is_err(), "ないものは消せない");
    }

    #[test]
    #[ignore = "ごみ箱に一瞬だけ物が入る"]
    fn never_deletes_what_does_not_fit() {
        let t = Temp::new("huge");
        let p = t.put("huge.bin", "x");
        // 中身のほとんどない、見かけだけ大きいファイル。ごみ箱の上限より大きいので、Windowsは完全に消そうとする
        let path = plain(&t, "huge.bin");
        let made = std::process::Command::new("fsutil").args(["sparse", "setflag", &path]).output().unwrap();
        assert!(made.status.success());
        std::fs::File::options().write(true).open(&p).unwrap().set_len(2 << 40).unwrap();
        let (_, room) = room(&path).unwrap();
        assert!(room < 2 << 40);
        let held = hold_extra(&path, false).unwrap();
        let r = Trash::new().put(&path);
        eprintln!("{r:?} / {:?}", whereabouts(&held).map(|p| p.len()));
        assert!(r.is_err() && p.exists());
        assert_eq!(whereabouts(&held).unwrap(), format!(r"\\?\{path}"), "動いていない");
    }
}
