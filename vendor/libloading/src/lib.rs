//! `libloading` クレートの代用品。**DLLを一切読み込まない。**
//!
//! 画面の表示に使う glutin は、OpenGLの準備に失敗すると予備の方法(EGL)に切り替え、
//! exeと同じフォルダの libEGL.dll や atioglxx.dll を読もうとする。管理者で動くツールでは、
//! ダウンロードフォルダに置かれた偽物を読まされるおそれがあるので、読み込む手段そのものをなくす。
//! 予備の方法は「使えない」と判断され、画面を開けなかったというエラーになる。
//!
//! glutin が使う分の型と関数だけを、同じ名前で用意している。`Library` は値を作れない型なので、
//! 読み込めたあとの処理は実行されない。

use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;

#[derive(Debug)]
pub struct Error;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DLLの読み込みは無効にしてあります")
    }
}

impl std::error::Error for Error {}

pub enum Library {}

impl Library {
    /// # Safety
    /// 何もしないので、常に安全。
    pub unsafe fn get<T>(&self, _name: &[u8]) -> Result<Symbol<'_, T>, Error> {
        match *self {}
    }
}

pub struct Symbol<'a, T> {
    library: &'a Library,
    kind: PhantomData<T>,
}

impl<T> Symbol<'_, T> {
    /// # Safety
    /// 何もしないので、常に安全。
    pub unsafe fn into_raw(self) -> os::windows::Symbol<T> {
        match *self.library {}
    }
}

impl<T> Deref for Symbol<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match *self.library {}
    }
}

pub mod os {
    pub mod windows {
        use super::super::{Deref, Error, PhantomData};

        pub const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x1000;

        pub enum Library {}

        impl Library {
            /// # Safety
            /// 何もしないので、常に安全。
            pub unsafe fn load_with_flags<P>(_name: P, _flags: u32) -> Result<Self, Error> {
                Err(Error)
            }
        }

        impl From<Library> for crate::Library {
            fn from(l: Library) -> Self {
                match l {}
            }
        }

        pub struct Symbol<T> {
            library: Library,
            kind: PhantomData<T>,
        }

        impl<T> Deref for Symbol<T> {
            type Target = T;
            fn deref(&self) -> &T {
                match self.library {}
            }
        }
    }
}
