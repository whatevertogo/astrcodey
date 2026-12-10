//! 存储阻塞 IO 执行包装。

use crate::StorageError;

/// 在阻塞线程池运行存储 IO，join 失败时映射为 [`StorageError::Io`]。
///
/// `noun` 用于 join 错误文案，标识被阻塞的存储操作。
pub(crate) async fn spawn_blocking_storage<F, T>(noun: &str, f: F) -> Result<T, StorageError>
where
    F: FnOnce() -> Result<T, StorageError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).await.map_err(|error| {
        StorageError::Io(std::io::Error::other(format!(
            "{noun} blocking task failed: {error}"
        )))
    })?
}
