//! 测试期 fork/exec 闸门（全 crate 共用）。
//!
//! 并行用例里某个线程 `fork` 时，会把其它线程「写打开的」文件 fd 一并继承；
//! 子进程在 `execve` 之前一直持有该 fd，此时别的用例去执行刚写好的桩脚本就会
//! 命中 `ETXTBSY`（`Text file busy`）。因此**任何** `spawn` 都必须在本闸门内
//! 完成——不只是写桩用例。
//!
//! 本模块只在 `cfg(test)` 编译；生产代码无引用。闸门覆盖「`fork` 到 `exec`
//! 完成」这段窗口：`Command::spawn` 返回时子进程已 exec，释放锁即安全。

#![cfg(test)]

use std::sync::{Mutex, MutexGuard};

static FORK_GUARD: Mutex<()> = Mutex::new(());

/// 进入 fork/exec 临界区；毒化锁按已获取处理（测试失败不应连带其它用例死锁）。
pub(crate) fn lock() -> MutexGuard<'static, ()> {
    FORK_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
