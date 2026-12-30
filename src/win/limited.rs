//! 管理者で動いていても、一部の仕事だけは管理者ではない権限で行うための道具。

use super::*;
use windows_sys::Win32::Foundation::GENERIC_ALL;
use windows_sys::Win32::Security::{
    ACL, ACL_REVISION, AddAccessAllowedAce, CheckTokenMembership, CreateRestrictedToken, CreateWellKnownSid, DuplicateTokenEx,
    InitializeAcl, LUA_TOKEN, RevertToSelf, SecurityImpersonation, SetTokenInformation, SID_AND_ATTRIBUTES,
    TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TokenDefaultDacl, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
    TokenImpersonation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TokenOwner, TOKEN_OWNER, TokenUser, TOKEN_USER,
    WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid, WinMediumLabelSid,
};
use windows_sys::Win32::System::Threading::SetThreadToken;

/// `f` を、管理者ではない権限で行う。その間に開いたり動かしたりできるのは、普段の自分にできることだけになる。
///
/// ファイルは名前で指すので、確かめてから使うまでの隙に、ほかのプログラムが別の場所へすり替えるおそれがある。
/// 権限を落としておけば、すり替えられても、そのプログラムが自分でできる以上のことは起きない。
/// 権限を落とせなければ、`f` を行わずにエラーを返す。
///
/// 落ちるのは今のスレッドだけ。`f` の中で別のスレッドを作ると、そちらは管理者のままになるので、作らないこと。
pub fn without_admin<T>(f: impl FnOnce() -> T) -> io::Result<T> {
    if is_elevated() { lowered(WinMediumLabelSid, f) } else { Ok(f()) }
}

/// 開いた札を閉じる。
struct Token(HANDLE);

impl Drop for Token {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// 元の権限に戻す。戻せないまま続けると何が起きるか分からないので、そのときは終わらせる。
struct Back;

impl Drop for Back {
    fn drop(&mut self) {
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort();
        }
    }
}

fn lowered<T>(level: WELL_KNOWN_SID_TYPE, f: impl FnOnce() -> T) -> io::Result<T> {
    let ok = |r: i32| if r == 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
    let sid = |kind| {
        let (mut buf, mut len) = ([0u64; 9], 72);
        ok(unsafe { CreateWellKnownSid(kind, null_mut(), buf.as_mut_ptr().cast(), &mut len) }).map(|()| buf)
    };
    unsafe {
        let mut h = null_mut();
        let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT;
        ok(OpenProcessToken(GetCurrentProcess(), access, &mut h))?;
        let own = Token(h);
        // 管理者のグループと、強い特権を外す
        ok(CreateRestrictedToken(own.0, LUA_TOKEN, 0, null(), 0, null(), 0, null(), &mut h))?;
        let limited = Token(h);
        let mut label = sid(level)?;
        let label = TOKEN_MANDATORY_LABEL { Label: SID_AND_ATTRIBUTES { Sid: label.as_mut_ptr().cast(), Attributes: 0x20 } };
        ok(SetTokenInformation(limited.0, TokenIntegrityLevel, (&raw const label).cast(), size_of::<TOKEN_MANDATORY_LABEL>() as u32))?;
        // 作るファイルの持ち主を、管理者のグループではなく自分にする
        let (mut user, mut len) = ([0u64; 32], 0);
        ok(GetTokenInformation(limited.0, TokenUser, user.as_mut_ptr().cast(), 256, &mut len))?;
        let me = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let owner = TOKEN_OWNER { Owner: me };
        ok(SetTokenInformation(limited.0, TokenOwner, (&raw const owner).cast(), size_of::<TOKEN_OWNER>() as u32))?;
        // 途中でWindowsの機能が作るものを、自分で使えるようにする。元のままだと、管理者のグループにしか許されない
        let mut acl = [0u64; 32];
        let list = acl.as_mut_ptr().cast::<ACL>();
        ok(InitializeAcl(list, size_of_val(&acl) as u32, ACL_REVISION))?;
        let mut system = sid(WinLocalSystemSid)?;
        for who in [me, system.as_mut_ptr().cast()] {
            ok(AddAccessAllowedAce(list, ACL_REVISION, GENERIC_ALL, who))?;
        }
        let access = TOKEN_DEFAULT_DACL { DefaultDacl: list };
        ok(SetTokenInformation(limited.0, TokenDefaultDacl, (&raw const access).cast(), size_of::<TOKEN_DEFAULT_DACL>() as u32))?;
        ok(DuplicateTokenEx(limited.0, TOKEN_QUERY | TOKEN_IMPERSONATE, null(), SecurityImpersonation, TokenImpersonation, &mut h))?;
        let token = Token(h);

        ok(SetThreadToken(null(), token.0))?;
        let _back = Back;
        // 本当に落ちたか。名ばかりの切り替えになることがあるので、使って確かめる
        let mut admins = sid(WinBuiltinAdministratorsSid)?;
        let mut member = 1;
        ok(CheckTokenMembership(null_mut(), admins.as_mut_ptr().cast(), &mut member))?;
        if member != 0 {
            return Err(io::Error::other("管理者の権限を外せませんでした"));
        }
        Ok(f())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::tests::Temp;
    use windows_sys::Win32::Security::WinLowLabelSid;

    /// 権限をさらに下げると、自分の一時フォルダも書き換えられなくなる。
    /// ごみ箱へ移すWindowsの機能も、この切り替えに従うことを確かめる。
    #[test]
    #[ignore = "従わなければ、ごみ箱に物が入る"]
    fn the_shell_obeys_lowered_rights() {
        let t = Temp::new("lowered");
        let p = t.put("a.txt", "x");
        let path = std::fs::canonicalize(&p).unwrap().display().to_string().trim_start_matches(r"\\?\").to_owned();
        let folder = p.with_file_name("空");
        std::fs::create_dir(&folder).unwrap();
        let folder = std::fs::canonicalize(&folder).unwrap().display().to_string().trim_start_matches(r"\\?\").to_owned();
        let r = lowered(WinLowLabelSid, || {
            let trash = trash::Trash::new();
            (std::fs::read(&p).is_ok(), std::fs::write(&p, "y").map_err(|e| e.kind()), trash.put(&path), trash.put(&folder))
        });
        eprintln!("{r:?} / {} {}", p.exists(), std::path::Path::new(&folder).exists());
        let (read, write, file, dir) = r.unwrap();
        assert!(read && write == Err(io::ErrorKind::PermissionDenied) && file.is_err() && dir.is_err());
        assert!(p.exists() && std::path::Path::new(&folder).exists());
        assert!(std::fs::write(&p, "z").is_ok(), "終わったら元に戻る");
    }

    /// 権限を外したまま、片づけを最後まで通せること。
    #[test]
    #[ignore = "ごみ箱に一瞬だけ物が入る"]
    fn clears_with_lowered_rights() {
        lowered(WinMediumLabelSid, || {
            assert!(crate::remove::Rules::load().is_some() && trash::is_same_user());
            crate::remove::tests::clear_with_the_real_bin();
        })
        .unwrap();
    }

    /// 管理者として動かしたときだけ意味がある。
    #[test]
    #[ignore = "管理者で動かす。ごみ箱に一瞬だけ物が入る"]
    fn admin_rights_are_really_dropped() {
        assert!(is_elevated(), "管理者で動かすこと");
        let t = Temp::new("admin");
        let plain = |p: &std::path::Path| std::fs::canonicalize(p).unwrap().display().to_string().trim_start_matches(r"\\?\").to_owned();
        // 管理者だけが触れるフォルダ
        let up = &t.0.join("管理者だけ");
        std::fs::create_dir(up).unwrap();
        let r = std::process::Command::new("icacls").arg(up).args(["/inheritance:r", "/grant", "*S-1-5-32-544:(OI)(CI)F"]).output().unwrap();
        assert!(r.status.success());
        let secret = t.put("管理者だけ/a.txt", "x");
        assert!(std::fs::read(&secret).is_ok(), "管理者なら読める");
        let (mine, path) = (t.put("自分の.txt", "y"), plain(&secret));
        let mine_path = plain(&mine);
        let held = trash::hold_extra(&mine_path, false).unwrap();
        let new = t.0.join("新しい.txt");
        let r = without_admin(|| {
            let bin = trash::Trash::new();
            (std::fs::read(&secret).is_ok(), std::fs::write(up.join("b"), "z").is_ok(), bin.put(&path).is_ok(), std::fs::write(&new, "n").is_ok(), bin.put(&mine_path))
        });
        eprintln!("{r:?}");
        let (read, wrote, removed, made, put) = r.unwrap();
        assert!(!read && !wrote && !removed && secret.exists(), "管理者にしかできないことは、できない");
        assert!(made && put.is_ok() && !mine.exists(), "普段の自分にできることは、できる");
        let place = trash::whereabouts(&held).unwrap();
        drop(held);
        trash::tests::clean_up(&place);
        assert!(std::fs::read(&secret).is_ok(), "終わったら元に戻る");
    }

    /// 画面と同じ流れで、管理者から権限を外して片づける。
    #[test]
    #[ignore = "管理者で動かす。ごみ箱に一瞬だけ物が入る"]
    fn clears_from_an_admin_process() {
        assert!(is_elevated(), "管理者で動かすこと");
        without_admin(|| {
            assert!(crate::remove::Rules::load().is_some(), "大事な場所が分かる");
            assert!(trash::is_same_user(), "本人だと分かる");
            crate::remove::tests::clear_with_the_real_bin();
        })
        .unwrap();
    }
}
