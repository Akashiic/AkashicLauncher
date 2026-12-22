//! Informações do sistema que o WebView não entrega: memória RAM instalada e se um
//! processo (o Java do jogo) continua aberto.

use std::path::Path;

/// RAM total do PC em MB. `None` quando o sistema não informa.
pub fn total_ram_mb() -> Option<u64> {
    #[cfg(windows)]
    {
        win::total_ram().map(|b| b / 1_048_576)
    }
    #[cfg(target_os = "linux")]
    {
        meminfo_total_mb(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

/// "MemTotal:       16314268 kB" → 15931
#[cfg(any(test, target_os = "linux"))]
fn meminfo_total_mb(text: &str) -> Option<u64> {
    let kb: u64 = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.split_whitespace().next()?.parse().ok()?;
    Some(kb / 1024)
}

/// O processo `pid` ainda existe e é mesmo o executável `exe`? (o sistema reaproveita
/// números de processo, então só o número não basta)
pub fn is_process(pid: u32, exe: &Path) -> bool {
    let same = |found: &Path| {
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
        name(found).is_some() && name(found) == name(exe)
    };
    #[cfg(windows)]
    {
        win::process_path(pid).is_some_and(|p| same(&p))
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|p| same(&p))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (pid, same);
        false
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::path::PathBuf;

    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page: u64,
        avail_page: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended: u64,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(process: *mut c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    pub fn total_ram() -> Option<u64> {
        // SAFETY: struct só de inteiros; `length` diz ao Windows o tamanho dela
        let mut s: MemoryStatusEx = unsafe { std::mem::zeroed() };
        s.length = std::mem::size_of::<MemoryStatusEx>() as u32;
        // SAFETY: ponteiro válido durante a chamada
        (unsafe { GlobalMemoryStatusEx(&mut s) } != 0).then_some(s.total_phys)
    }

    /// Caminho do executável de um processo que ainda está rodando.
    pub fn process_path(pid: u32) -> Option<PathBuf> {
        // SAFETY: o handle é conferido e fechado antes de sair; os buffers vivem
        // durante as chamadas e `size` guarda a capacidade deles em caracteres.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut code = 0u32;
            let mut buf = vec![0u16; 32_768];
            let mut size = buf.len() as u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE && QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut size) != 0;
            CloseHandle(h);
            ok.then(|| PathBuf::from(String::from_utf16_lossy(&buf[..size as usize])))
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    ram_mb: Option<u64>,
}

#[tauri::command]
pub fn system_info() -> SystemInfo {
    SystemInfo { ram_mb: total_ram_mb() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_a_memoria_do_pc() {
        assert_eq!(meminfo_total_mb("MemTotal:       16314268 kB\nMemFree: 1 kB\n"), Some(15931));
        assert_eq!(meminfo_total_mb("nada"), None);
        if cfg!(any(windows, target_os = "linux")) {
            assert!(total_ram_mb().is_some_and(|mb| mb > 256));
        }
    }

    #[test]
    fn reconhece_o_proprio_processo() {
        if cfg!(any(windows, target_os = "linux")) {
            let me = std::env::current_exe().unwrap();
            assert!(is_process(std::process::id(), &me));
            assert!(!is_process(std::process::id(), Path::new("outro-programa.exe")), "número reaproveitado por outro programa");
        }
        assert!(!is_process(u32::MAX - 1, Path::new("java")));
    }
}
