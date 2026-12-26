//! よく見る大物フォルダの一言メモ。整理してよいものかの目安に使う。

/// `at_root` はドライブ直下かどうか。
pub fn hint(name: &str, at_root: bool) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    if at_root {
        let h = match n.as_str() {
            "windows" => "Windows本体。手で消さない",
            "windows.old" => "以前のWindows。「ディスク クリーンアップ」で消せる",
            "program files" | "program files (x86)" => "アプリ本体。減らすならアンインストールで",
            "programdata" => "アプリの共有データ。手で消さない",
            "pagefile.sys" | "swapfile.sys" => "仮想メモリ。Windowsが管理",
            "hiberfil.sys" => "休止状態用。休止状態を無効にすると消える",
            "$recycle.bin" => "ごみ箱。空にすると減る",
            "system volume information" => "復元ポイントなど。「システムの保護」で調整",
            "$mft" | "$logfile" | "$extend" | "$bitmap" | "$secure" => "NTFSの管理領域。消せない",
            _ => "",
        };
        if !h.is_empty() {
            return Some(h);
        }
    }
    if n.ends_with(".vhdx") {
        return Some("WSLや仮想マシンのディスク。中身を消しても自動では縮まない");
    }
    Some(match n.as_str() {
        "winsxs" => "Windowsの部品置き場。手で消さない",
        "softwaredistribution" => "Windows Updateの作業用",
        "node_modules" => "npm等で入れ直せる",
        "appdata" => "アプリの設定・データ・キャッシュ",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::hint;

    #[test]
    fn root_only_hints_do_not_leak_into_subfolders() {
        assert!(hint("Windows", true).is_some());
        assert!(hint("Windows", false).is_none());
        assert!(hint("ext4.VHDX", false).is_some());
        assert!(hint("写真", true).is_none());
    }
}
