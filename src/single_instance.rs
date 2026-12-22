//! Защита от нескольких копий L2 Death Notifier: именованный мьютекс Windows.
//!
//! Пока жив первый процесс, мьютекс `"Local\\L2DeathNotifier_SingleInstance_Mutex"`
//! держится им; второй запуск видит `ERROR_ALREADY_EXISTS`, активирует окно уже
//! работающей копии (разворачивает из трея/фона) и выходит с кодом 0, не трогая
//! config.json и не запуская монитор/Telegram-потоки. Это убирает дубли
//! уведомлений в Telegram, несколько иконок в трее и конфликты записи настроек.

use crate::win;

/// Имя именованного мьютекса единственного экземпляра (сессия пользователя).
pub const MUTEX_NAME: &str = "Local\\L2DeathNotifier_SingleInstance_Mutex";

/// Результат попытки захватить единственность.
pub enum SingleInstance {
    /// Мьютекс создан впервые — можно запускать приложение. Guard держит
    /// handle до конца жизни процесса.
    Created(SingleInstanceGuard),
    /// Копия уже работает: активировать её окно и выйти.
    AlreadyRunning,
}

/// RAII-guard единственного экземпляра: держит handle мьютекса, пока жив.
/// При drop (выход/закрытие) handle закрывается; при падении процесса ОС
/// освободит мьютекс сама.
pub struct SingleInstanceGuard {
    handle: win::HANDLE,
    #[allow(dead_code)]
    name: String,
}

impl SingleInstanceGuard {
    /// Пытается создать мьютекс `name`.
    pub fn acquire(name: &str) -> Result<SingleInstance, u32> {
        let (created, handle) = win::create_named_mutex(name)?;
        if created {
            Ok(SingleInstance::Created(SingleInstanceGuard {
                handle,
                name: name.to_string(),
            }))
        } else {
            // Копия уже работает: закрываем полученный handle, иначе он бы
            // держал мьютекс даже после выхода работающей копии.
            // handle freshly создан create_named_mutex — валидный kernel-handle.
            unsafe { win::close_handle(handle) };
            Ok(SingleInstance::AlreadyRunning)
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // handle получен из create_named_mutex — валидный kernel-handle.
        unsafe { win::close_handle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_first_acquire_created_second_sees_already_running() {
        // Отдельное имя теста: боевой мьютекс не трогаем.
        let name = "Local\\L2DeathNotifier_SingleInstance_UnitTest";
        let guard = match SingleInstanceGuard::acquire(name)
            .expect("CreateMutexW должен создать тестовый мьютекс")
        {
            SingleInstance::Created(g) => g,
            SingleInstance::AlreadyRunning => {
                panic!("первый guard должен создаваться успешно");
            }
        };
        // Второй guard в том же процессе/потоке видит ERROR_ALREADY_EXISTS.
        match SingleInstanceGuard::acquire(name)
            .expect("второе открытие тестового мьютекса должно работать")
        {
            SingleInstance::AlreadyRunning => {}
            SingleInstance::Created(_) => panic!("второй guard должен видеть копию"),
        }
        // После освобождения первого guard'а мьютекс снова свободен.
        drop(guard);
        match SingleInstanceGuard::acquire(name)
            .expect("повторное создание тестового мьютекса должно работать")
        {
            SingleInstance::Created(_g2) => {}
            SingleInstance::AlreadyRunning => {
                panic!("после drop guard'а мьютекс должен быть свободен");
            }
        }
    }
}
