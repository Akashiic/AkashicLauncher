//! Forbidden Series Launcher — processo nativo (Tauri 2 + Rust).
//!
//! A interface (React + cena 3D) roda no WebView do sistema; aqui ficam só as
//! partes nativas: bandeja, configurações em disco e abertura de pastas/links.
//! É também o lugar da lógica pesada que vem depois (download, extração, Java).

mod auth;
mod frame;
mod game;
mod store;
mod system;
mod updater;

use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Duration,
};

use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WindowEvent, Wry,
};
use tauri_plugin_opener::OpenerExt;

/// Itens da bandeja que mudam com o estado do jogo.
struct Tray {
    icon: TrayIcon<Wry>,
    stop_game: MenuItem<Wry>,
}

/// A janela já apareceu alguma vez? Ela nasce oculta e quem a mostra é a interface.
static SHOWN: AtomicBool = AtomicBool::new(false);

/// Se a interface não carregar (WebView com defeito), a janela ficaria oculta para sempre e
/// abrir o launcher pareceria não fazer nada: depois de um tempo ela aparece de qualquer jeito.
fn show_if_stuck(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(12));
        let visible = app.get_webview_window("main").is_some_and(|w| w.is_visible().unwrap_or(false));
        if !visible && !SHOWN.load(Ordering::Relaxed) {
            eprintln!("[janela] a interface não respondeu: mostrando a janela mesmo assim");
            show_launcher(&app);
        }
    });
}

/// Sem o WebView2 (Windows 10 enxuto, ou desinstalado) não há como desenhar a janela: avisa
/// com uma caixa do próprio Windows em vez de fechar em silêncio.
#[cfg(windows)]
fn has_webview() -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: *mut std::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }
    if tauri::webview_version().is_ok() {
        return true;
    }
    let wide = |s: &str| std::ffi::OsStr::new(s).encode_wide().chain([0]).collect::<Vec<u16>>();
    let text = wide("O launcher precisa do Microsoft Edge WebView2, que não está instalado neste PC.\n\nAbra o ForbiddenSeries-Setup.exe de novo (ele instala o WebView2) ou baixe em:\nhttps://developer.microsoft.com/microsoft-edge/webview2");
    let caption = wide("Forbidden Series");
    // SAFETY: textos UTF-16 terminados em zero, vivos durante a chamada; 0x10 = ícone de erro.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x10) };
    false
}

#[cfg(not(windows))]
fn has_webview() -> bool {
    true
}

/// Mostra e foca o launcher (bandeja, segunda instância ou fim do jogo).
fn show_launcher(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        let _ = app.emit("window:visible", true);
    }
}

fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    game::data_root(app).map_err(|e| e.to_string())
}

fn settings_file(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(data_dir(app)?.join("settings.json"))
}

// ---------------------------------------------------------------------------
// Configurações (JSON local na pasta de dados do app)
// ---------------------------------------------------------------------------

/// Uma gravação por vez: duas juntas disputariam o mesmo arquivo temporário.
static SETTINGS_LOCK: Mutex<()> = Mutex::new(());

/// `None` = ainda não há configurações salvas. Erro = existem, mas não deu para ler
/// agora: a interface não pode gravar por cima (apagaria os perfis).
#[tauri::command]
fn settings_load(app: AppHandle) -> Result<Option<serde_json::Value>, String> {
    let _one = SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    store::load(&settings_file(&app)?)
}

#[tauri::command]
fn settings_save(app: AppHandle, data: serde_json::Value) -> Result<String, String> {
    let _one = SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = settings_file(&app)?;
    store::save(&file, &data)?;
    Ok(file.display().to_string())
}

#[tauri::command]
fn settings_path(app: AppHandle) -> Result<String, String> {
    Ok(settings_file(&app)?.display().to_string())
}

// ---------------------------------------------------------------------------
// Pastas e links
// ---------------------------------------------------------------------------

#[tauri::command]
fn open_game_dir(app: AppHandle) -> Result<String, String> {
    let dir = game::paths(&app).map_err(|e| e.to_string())?.instance;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.display().to_string();
    app.opener()
        .open_path(path.clone(), None::<&str>)
        .map_err(|e| e.to_string())?;
    Ok(path)
}

/// Links externos: só HTTPS e só dos sites que o launcher usa (lista abaixo).
#[tauri::command]
fn open_external(app: AppHandle, url: String) -> Result<(), String> {
    let u = url::Url::parse(&url).map_err(|e| e.to_string())?;
    let host = u.host_str().unwrap_or_default();
    // GitHub (releases) e as páginas oficiais do login Microsoft/Xbox/Minecraft
    // e os sites de driver de vídeo (diagnóstico de crash)
    const HOSTS: [&str; 10] = [
        "github.com",
        "login.microsoftonline.com",
        "login.live.com",
        "account.microsoft.com",
        "www.xbox.com",
        "www.minecraft.net",
        "www.nvidia.com",
        "www.amd.com",
        "www.intel.com",
        "www.intel.com.br",
    ];
    let allowed = u.scheme() == "https" && (HOSTS.contains(&host) || host.ends_with(".github.com"));
    if !allowed {
        return Err("link não permitido".into());
    }
    app.opener()
        .open_url(u.as_str(), None::<&str>)
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Bandeja
// ---------------------------------------------------------------------------

/// A interface avisa quando o jogo abre/fecha: atualiza o menu e a dica da bandeja.
#[tauri::command]
fn set_game_running(tray: State<'_, Option<Tray>>, running: bool) {
    if let Some(tray) = tray.inner() {
        let _ = tray.stop_game.set_enabled(running);
        let tip = if running { "Forbidden Series · jogo em execução" } else { "Forbidden Series" };
        let _ = tray.icon.set_tooltip(Some(tip));
    }
}

fn create_tray(app: &AppHandle) -> tauri::Result<Tray> {
    let open = MenuItem::with_id(app, "open", "Abrir launcher", true, None::<&str>)?;
    let stop_game = MenuItem::with_id(app, "stop-game", "Fechar o jogo", false, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Sair", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &stop_game, &PredefinedMenuItem::separator(app)?, &quit])?;

    let icon = TrayIconBuilder::with_id("main")
        .icon(Image::from_bytes(include_bytes!("../icons/tray@2x.png"))?)
        .tooltip("Forbidden Series")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_launcher(app),
            "stop-game" => {
                // fecha o processo do jogo direto (a interface recebe `game:exit`)
                if !app.state::<game::GameState>().stop() {
                    let _ = app.emit("tray:stop-game", ());
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_launcher(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(Tray { icon, stop_game })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if !has_webview() {
        return;
    }
    tauri::Builder::default()
        // abrir o launcher de novo só traz a janela existente para frente
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_launcher(app)))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updater::PendingUpdate::default())
        .manage(game::GameState::default())
        .manage(auth::AuthState::default())
        // o WebView2 não avisa a página quando a janela é minimizada ou some na bandeja:
        // a interface pausa a cena 3D e as animações com este evento
        .on_window_event(|win, event| {
            if win.label() == "main" && matches!(event, WindowEvent::Focused(_) | WindowEvent::Resized(_)) {
                let visible = win.is_visible().unwrap_or(true) && !win.is_minimized().unwrap_or(false);
                if visible {
                    SHOWN.store(true, Ordering::Relaxed);
                }
                let _ = win.app_handle().emit("window:visible", visible);
            }
        })
        .setup(|app| {
            // dados na pasta .forbiddenseries (move da pasta antiga, se houver)
            game::migrate_data(app.handle());
            // sem a linha de 1 px do Windows em volta da janela sem moldura
            if let Some(w) = app.get_webview_window("main") {
                frame::apply(&w);
            }
            show_if_stuck(app.handle().clone());
            let tray = match create_tray(app.handle()) {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("[bandeja] indisponível neste sistema: {e}");
                    None
                }
            };
            app.manage(tray);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            settings_load,
            settings_save,
            settings_path,
            open_game_dir,
            open_external,
            set_game_running,
            system::system_info,
            game::game_play,
            game::game_cancel,
            game::game_stop,
            game::game_installed,
            game::game_verify,
            game::game_update_plan,
            game::game_mods,
            game::gpu::gpu_info,
            updater::launcher_check_update,
            updater::launcher_install_update,
            auth::auth_configured,
            auth::auth_login,
            auth::auth_cancel,
            auth::auth_refresh,
            auth::auth_forget
        ])
        .run(tauri::generate_context!())
        .expect("erro ao iniciar o launcher");
}
