//! Autoclicker Windows minimaliste.
//!
//! Architecture (deux fils d'execution) :
//!   * le fil principal enregistre F6/F7 comme raccourcis globaux
//!     (`RegisterHotKey`) puis se bloque dans une boucle de messages Win32.
//!     Il ne consomme aucun CPU tant qu'aucune touche n'est pressee ;
//!   * un fil secondaire envoie les clics via `SendInput`, cadence par une
//!     minuterie attendable haute resolution (`CreateWaitableTimerEx` +
//!     `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`), donc sans attente active.
//!
//! Les deux fils se coordonnent avec un `Mutex` + `Condvar` : en pause, le fil
//! de clic est reellement endormi (0 % CPU) au lieu de scruter un booleen.

use std::fmt;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, GetCurrentThreadId, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, SendInput, UnregisterHotKey, INPUT, INPUT_0, INPUT_MOUSE, MOD_NOREPEAT,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, VK_F6, VK_F7,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PostThreadMessageW, MSG, WM_HOTKEY, WM_QUIT,
};

// ---------------------------------------------------------------------------
// Constantes
// ---------------------------------------------------------------------------

/// Identifiants des raccourcis globaux (uniques pour le fil qui les enregistre).
const HOTKEY_TOGGLE: i32 = 1;
const HOTKEY_QUIT: i32 = 2;

/// Cadence par defaut, en clics par seconde.
const DEFAULT_CPS: f64 = 1000.0;
/// Bornes acceptees : au-dela, la plupart des applications cibles ne suivent
/// plus et l'on sature inutilement la file d'entrees du systeme.
const MIN_CPS: f64 = 0.1;
const MAX_CPS: f64 = 1000.0;

/// Droits demandes sur l'objet minuterie (equivalent de `TIMER_ALL_ACCESS`).
const TIMER_ALL_ACCESS: u32 = 0x001F_0003;

/// Duree maximale d'une tranche d'attente entre deux clics : borne le delai de
/// prise en compte de F6/F7 quand la cadence demandee est tres lente.
const MAX_WAIT_SLICE: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// Erreurs
// ---------------------------------------------------------------------------

/// Erreur applicative : soit un mauvais usage de la ligne de commande, soit un
/// appel Win32 en echec (on conserve le contexte pour un message lisible).
#[derive(Debug)]
enum AppError {
    Usage(String),
    Win32 {
        context: &'static str,
        source: windows::core::Error,
    },
}

impl AppError {
    fn win32(context: &'static str, source: windows::core::Error) -> Self {
        AppError::Win32 { context, source }
    }

    /// Derniere erreur Win32 du fil courant (`GetLastError`).
    fn last_os_error(context: &'static str) -> Self {
        AppError::win32(context, windows::core::Error::from_thread())
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppError::Usage(msg) => write!(f, "{msg}"),
            AppError::Win32 { context, source } => write!(f, "{context} a echoue : {source}"),
        }
    }
}

impl std::error::Error for AppError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AppError::Usage(_) => None,
            AppError::Win32 { source, .. } => Some(source),
        }
    }
}

type Result<T> = std::result::Result<T, AppError>;

// ---------------------------------------------------------------------------
// Etat partage entre le fil de raccourcis et le fil de clic
// ---------------------------------------------------------------------------

#[derive(Default)]
struct State {
    /// `true` = les clics sont en cours d'envoi.
    active: bool,
    /// `true` = arret demande (F7, ou fin du programme).
    quit: bool,
}

/// Point de synchronisation : le fil de clic attend sur la `Condvar`, le fil
/// principal la reveille depuis la boucle de messages.
struct Controls {
    state: Mutex<State>,
    signal: Condvar,
}

/// Raison du reveil du fil de clic.
enum Wake {
    /// Le fil doit cliquer ; `resumed` = il sortait d'une pause.
    Run { resumed: bool },
    /// Le fil doit s'arreter.
    Quit,
}

impl Controls {
    fn new() -> Self {
        Controls {
            state: Mutex::new(State::default()),
            signal: Condvar::new(),
        }
    }

    /// Bascule actif/pause. Renvoie le nouvel etat.
    fn toggle(&self) -> bool {
        // `unwrap` : un `Mutex` empoisonne signifierait qu'un fil a panique en
        // section critique ; il n'y a alors rien de sensible a faire ici.
        let mut state = self.state.lock().unwrap();
        state.active = !state.active;
        let active = state.active;
        drop(state);
        self.signal.notify_all();
        active
    }

    /// Demande l'arret du fil de clic.
    fn request_quit(&self) {
        let mut state = self.state.lock().unwrap();
        state.quit = true;
        drop(state);
        self.signal.notify_all();
    }

    /// Bloque tant que l'autoclicker est en pause (sans consommer de CPU).
    fn wait_runnable(&self) -> Wake {
        let mut state = self.state.lock().unwrap();
        let mut waited = false;
        while !state.active && !state.quit {
            state = self.signal.wait(state).unwrap();
            waited = true;
        }
        if state.quit {
            Wake::Quit
        } else {
            Wake::Run { resumed: waited }
        }
    }

    fn is_active(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.active && !state.quit
    }
}

// ---------------------------------------------------------------------------
// Minuterie haute resolution
// ---------------------------------------------------------------------------

/// Minuterie attendable Win32. Contrairement a `thread::sleep`, elle offre une
/// precision de l'ordre de 0,5 ms (drapeau haute resolution, Windows 10 1803+)
/// tout en laissant le fil endormi : aucune attente active.
struct HighResTimer {
    handle: HANDLE,
    /// `true` si l'on a du relever la resolution globale de l'horloge systeme,
    /// faute de minuterie haute resolution disponible.
    raised_clock_resolution: bool,
}

impl HighResTimer {
    fn new() -> Result<Self> {
        // Chemin nominal : minuterie haute resolution, sans effet global.
        let high_res = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if let Ok(handle) = high_res {
            return Ok(HighResTimer {
                handle,
                raised_clock_resolution: false,
            });
        }

        // Repli pour les Windows anterieurs a 10 1803 : minuterie classique,
        // dont la granularite (~15,6 ms) est ramenee a 1 ms par
        // `timeBeginPeriod` (releve la resolution pour tout le systeme, d'ou
        // le `timeEndPeriod` symetrique dans `Drop`).
        let handle = unsafe { CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS) }
            .map_err(|e| AppError::win32("CreateWaitableTimerExW", e))?;
        unsafe { timeBeginPeriod(1) };
        Ok(HighResTimer {
            handle,
            raised_clock_resolution: true,
        })
    }

    /// Endort le fil courant pendant `duration`.
    fn sleep(&self, duration: Duration) -> Result<()> {
        // `SetWaitableTimer` attend des unites de 100 ns ; une valeur negative
        // designe un delai relatif (positive = date absolue FILETIME).
        let ticks = (duration.as_nanos() / 100).min(i64::MAX as u128) as i64;
        if ticks == 0 {
            return Ok(());
        }
        let due_time = -ticks;

        unsafe { SetWaitableTimer(self.handle, &due_time, 0, None, None, false) }
            .map_err(|e| AppError::win32("SetWaitableTimer", e))?;

        match unsafe { WaitForSingleObject(self.handle, INFINITE) } {
            WAIT_OBJECT_0 => Ok(()),
            _ => Err(AppError::last_os_error("WaitForSingleObject")),
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
            if self.raised_clock_resolution {
                timeEndPeriod(1);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Envoi des clics
// ---------------------------------------------------------------------------

/// Envoie un clic gauche complet (appui + relachement) a la position actuelle
/// du curseur. Les deux evenements partent dans le meme appel `SendInput` afin
/// qu'aucune autre entree ne puisse s'intercaler entre eux.
fn send_left_click() -> Result<()> {
    let mouse_event = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0, // 0 = horodatage attribue par le systeme
                dwExtraInfo: 0,
            },
        },
    };

    let inputs = [
        mouse_event(MOUSEEVENTF_LEFTDOWN),
        mouse_event(MOUSEEVENTF_LEFTUP),
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };

    if sent as usize != inputs.len() {
        // Cas typique : la fenetre cible tourne en mode eleve (UIPI bloque
        // l'injection depuis un processus non eleve).
        return Err(AppError::last_os_error("SendInput"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Boucle de clic (fil secondaire)
// ---------------------------------------------------------------------------

/// Boucle de clic cadencee. Le rythme suit une echeance absolue (`next`) plutot
/// qu'une accumulation de `sleep`, ce qui evite la derive au fil du temps.
fn click_loop(controls: &Controls, period: Duration, counter: &AtomicU64) -> Result<()> {
    let timer = HighResTimer::new()?;
    let mut next = Instant::now();

    loop {
        match controls.wait_runnable() {
            Wake::Quit => return Ok(()),
            // Sortie de pause : on repart de maintenant pour ne pas envoyer
            // d'un coup tous les clics « manques » pendant la pause.
            Wake::Run { resumed: true } => next = Instant::now(),
            Wake::Run { resumed: false } => {}
        }

        // Attente jusqu'a la prochaine echeance, decoupee en tranches : aux
        // cadences lentes (une periode peut valoir 10 s a 0,1 clic/s), cela
        // borne le temps de reaction a F6/F7 sans rien coter aux cadences
        // usuelles, ou la periode est plus courte qu'une tranche.
        while let Some(remaining) = next.checked_duration_since(Instant::now()) {
            // L'etat a pu changer pendant l'attente (F6/F7).
            if !controls.is_active() {
                break;
            }
            timer.sleep(remaining.min(MAX_WAIT_SLICE))?;
        }
        if !controls.is_active() {
            continue;
        }

        send_left_click()?;
        counter.fetch_add(1, Ordering::Relaxed);

        next += period;
        // Si l'on est en retard (cadence plus rapide que ce que la machine
        // tient), on abandonne le retard au lieu de cliquer en rafale.
        let now = Instant::now();
        if next < now {
            next = now;
        }
    }
}

// ---------------------------------------------------------------------------
// Ligne de commande
// ---------------------------------------------------------------------------

enum Command {
    Run { cps: f64 },
    Help,
}

fn usage() -> String {
    format!(
        "Autoclicker Windows\n\
         \n\
         USAGE :\n\
         \x20 autoclicker [CPS]\n\
         \x20 autoclicker --cps <CPS>\n\
         \n\
         OPTIONS :\n\
         \x20 -c, --cps <CPS>   Cadence en clics par seconde \
         ({MIN_CPS} a {MAX_CPS}, defaut {DEFAULT_CPS})\n\
         \x20 -h, --help        Affiche cette aide\n\
         \n\
         RACCOURCIS (globaux, meme fenetre inactive) :\n\
         \x20 F6                Active / met en pause les clics\n\
         \x20 F7                Quitte le programme"
    )
}

fn parse_args<I: Iterator<Item = String>>(args: I) -> Result<Command> {
    let mut cps: Option<f64> = None;
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" | "/?" => return Ok(Command::Help),
            "-c" | "--cps" => {
                let value = args.next().ok_or_else(|| {
                    AppError::Usage(format!("l'option `{arg}` attend une valeur"))
                })?;
                if cps.is_some() {
                    return Err(AppError::Usage("cadence indiquee deux fois".to_owned()));
                }
                cps = Some(parse_cps(&value)?);
            }
            // Forme collee `--cps=15`.
            other if other.starts_with("--cps=") => {
                if cps.is_some() {
                    return Err(AppError::Usage("cadence indiquee deux fois".to_owned()));
                }
                cps = Some(parse_cps(&other["--cps=".len()..])?);
            }
            // Argument positionnel : la cadence.
            other if !other.starts_with('-') => {
                if cps.is_some() {
                    return Err(AppError::Usage(format!("argument en trop : `{other}`")));
                }
                cps = Some(parse_cps(other)?);
            }
            other => return Err(AppError::Usage(format!("option inconnue : `{other}`"))),
        }
    }

    Ok(Command::Run {
        cps: cps.unwrap_or(DEFAULT_CPS),
    })
}

fn parse_cps(raw: &str) -> Result<f64> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| AppError::Usage(format!("cadence invalide : `{raw}` n'est pas un nombre")))?;

    // Le test de bornes ecarte aussi NaN et les infinis (toute comparaison
    // avec NaN etant fausse).
    if !(MIN_CPS..=MAX_CPS).contains(&value) {
        return Err(AppError::Usage(format!(
            "cadence hors bornes : `{raw}` (attendu entre {MIN_CPS} et {MAX_CPS} clics/s)"
        )));
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// Raccourcis globaux + boucle de messages (fil principal)
// ---------------------------------------------------------------------------

/// Enregistre F6/F7 et les libere automatiquement a la destruction.
struct Hotkeys;

impl Hotkeys {
    fn register() -> Result<Self> {
        // `MOD_NOREPEAT` : une seule notification par appui, meme si la touche
        // reste enfoncee. Fenetre `None` => les messages `WM_HOTKEY` arrivent
        // dans la file du fil appelant.
        unsafe { RegisterHotKey(None, HOTKEY_TOGGLE, MOD_NOREPEAT, VK_F6.0 as u32) }.map_err(
            |e| {
                AppError::win32(
                    "RegisterHotKey(F6) — touche deja utilisee par un autre programme ?",
                    e,
                )
            },
        )?;

        if let Err(e) = unsafe { RegisterHotKey(None, HOTKEY_QUIT, MOD_NOREPEAT, VK_F7.0 as u32) } {
            unsafe {
                let _ = UnregisterHotKey(None, HOTKEY_TOGGLE);
            }
            return Err(AppError::win32(
                "RegisterHotKey(F7) — touche deja utilisee par un autre programme ?",
                e,
            ));
        }
        Ok(Hotkeys)
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        unsafe {
            let _ = UnregisterHotKey(None, HOTKEY_TOGGLE);
            let _ = UnregisterHotKey(None, HOTKEY_QUIT);
        }
    }
}

/// Boucle de messages : reste bloquee dans `GetMessageW` (0 % CPU) jusqu'a la
/// reception d'un `WM_HOTKEY`, ou d'un `WM_QUIT` poste par le fil de clic en
/// cas d'erreur fatale.
fn hotkey_loop(controls: &Controls) -> Result<()> {
    let mut msg = MSG::default();
    loop {
        // `GetMessageW` renvoie 0 sur `WM_QUIT` et -1 sur erreur.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        match ret.0 {
            0 => return Ok(()),
            -1 => return Err(AppError::last_os_error("GetMessageW")),
            _ => {}
        }

        if msg.message != WM_HOTKEY {
            continue;
        }

        match msg.wParam.0 as i32 {
            HOTKEY_TOGGLE => {
                if controls.toggle() {
                    println!("[F6] Clics ACTIFS");
                } else {
                    println!("[F6] Clics EN PAUSE");
                }
            }
            HOTKEY_QUIT => {
                println!("[F7] Arret...");
                return Ok(());
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Point d'entree
// ---------------------------------------------------------------------------

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err @ AppError::Usage(_)) => {
            eprintln!("Erreur : {err}\n\n{}", usage());
            ExitCode::from(2)
        }
        Err(err) => {
            eprintln!("Erreur : {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cps = match parse_args(std::env::args().skip(1))? {
        Command::Help => {
            println!("{}", usage());
            return Ok(());
        }
        Command::Run { cps } => cps,
    };

    let period = Duration::from_secs_f64(1.0 / cps);

    // Les raccourcis sont pris avant de lancer le fil de clic : en cas d'echec,
    // on sort sans rien avoir demarre.
    let _hotkeys = Hotkeys::register()?;

    println!("Autoclicker pret — {cps} clic(s)/s (periode {period:.3?})");
    println!("  F6 : activer / mettre en pause");
    println!("  F7 : quitter");
    println!("Etat initial : EN PAUSE");

    let controls = Arc::new(Controls::new());
    let counter = Arc::new(AtomicU64::new(0));

    // En cas d'erreur fatale, le fil de clic previent le fil principal en
    // postant `WM_QUIT` dans sa file de messages (`PostQuitMessage` ne vaut que
    // pour le fil courant, il ne peut donc pas servir ici).
    let main_thread_id = unsafe { GetCurrentThreadId() };

    let worker = {
        let controls = Arc::clone(&controls);
        let counter = Arc::clone(&counter);
        std::thread::spawn(move || {
            let result = click_loop(&controls, period, &counter);
            if result.is_err() {
                unsafe {
                    let _ = PostThreadMessageW(main_thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            result
        })
    };

    let loop_result = hotkey_loop(controls.as_ref());

    // Quoi qu'il arrive, on reveille le fil de clic pour qu'il se termine.
    controls.request_quit();
    let worker_result = worker
        .join()
        .map_err(|_| AppError::Usage("le fil de clic a panique".to_owned()))?;

    println!(
        "Termine — {} clic(s) envoye(s).",
        counter.load(Ordering::Relaxed)
    );

    // L'erreur du fil de clic est la plus informative : on la remonte d'abord.
    worker_result.and(loop_result)
}

// ---------------------------------------------------------------------------
// Tests (`cargo test`) — la partie testable sans injecter d'entrees.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    fn cps_of(args: &[&str]) -> f64 {
        match parse(args).unwrap() {
            Command::Run { cps } => cps,
            Command::Help => panic!("aide inattendue pour {args:?}"),
        }
    }

    #[test]
    fn cadence_par_defaut() {
        assert_eq!(cps_of(&[]), DEFAULT_CPS);
    }

    #[test]
    fn formes_acceptees() {
        for args in [
            vec!["25"],
            vec!["-c", "25"],
            vec!["--cps", "25"],
            vec!["--cps=25"],
            vec![" 25 "],
        ] {
            assert_eq!(cps_of(&args), 25.0, "args = {args:?}");
        }
    }

    #[test]
    fn aide() {
        assert!(matches!(parse(&["--help"]).unwrap(), Command::Help));
        assert!(matches!(parse(&["-h"]).unwrap(), Command::Help));
    }

    #[test]
    fn entrees_invalides() {
        for args in [
            vec!["abc"],      // pas un nombre
            vec!["0"],        // sous MIN_CPS
            vec!["-5"],       // negatif (vu comme une option inconnue)
            vec!["100000"],   // au-dessus de MAX_CPS
            vec!["NaN"],      // non fini
            vec!["inf"],      // non fini
            vec!["-c"],       // valeur manquante
            vec!["--wat"],    // option inconnue
            vec!["10", "20"], // argument en trop
        ] {
            assert!(
                matches!(parse(&args), Err(AppError::Usage(_))),
                "aurait du echouer : {args:?}"
            );
        }
    }

    #[test]
    fn bornes_incluses() {
        assert_eq!(cps_of(&["0.1"]), MIN_CPS);
        assert_eq!(cps_of(&["1000"]), MAX_CPS);
    }
}
