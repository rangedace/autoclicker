# autoclicker

Autoclicker Windows minimaliste écrit en Rust : clic gauche injecté via
`SendInput`, cadence réglable, raccourcis globaux F6 / F7, consommation CPU
quasi nulle.

Une seule dépendance : le crate [`windows`](https://crates.io/crates/windows)
(liaisons Win32 officielles Microsoft), avec uniquement les modules nécessaires.

## Fonctionnalités

| | |
|---|---|
| Clic | Bouton gauche, à la position courante du curseur (`SendInput`, appui + relâchement dans le même appel) |
| **F6** | Active / met en pause les clics (raccourci global : fonctionne même si la console n'a pas le focus) |
| **F7** | Quitte proprement (raccourcis libérés, compteur de clics affiché) |
| Cadence | Argument CLI en clics/seconde, de 0,1 à 1000, défaut 10 |
| Minuterie | `CreateWaitableTimerExW` + `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` (précision ~0,5 ms) — attente bloquante, **pas** de boucle d'attente active |
| En pause | Le fil de clic dort sur une `Condvar` et le fil principal est bloqué dans `GetMessageW` : 0 % CPU |

## Prérequis

1. **Rust stable** (édition 2021) — <https://rustup.rs>
2. **Le linker MSVC**, requis par la cible par défaut `x86_64-pc-windows-msvc` :
   *Visual Studio Build Tools* avec la charge de travail « Développement Desktop
   en C++ » (inclut le SDK Windows).

   ```powershell
   winget install --id Microsoft.VisualStudio.2022.BuildTools ^
     --override "--quiet --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
   ```

   Variante MinGW / MSYS2, si vous préférez éviter MSVC :

   ```bash
   # dans un shell MSYS2
   pacman -S mingw-w64-x86_64-gcc mingw-w64-x86_64-binutils
   ```

   ```powershell
   rustup toolchain install stable-x86_64-pc-windows-gnu
   $env:PATH = "C:\msys64\mingw64\bin;$env:PATH"   # dlltool.exe, as.exe, ld.exe
   cargo +stable-x86_64-pc-windows-gnu build --release
   ```

   Le `PATH` vers `mingw64\bin` est indispensable : le crate `windows` déclare
   ses imports en `raw-dylib`, ce qui pousse rustc à générer des bibliothèques
   d'import avec `dlltool`, lequel a besoin de l'assembleur `as`. Le MinGW
   embarqué par rustup ne fournit pas `as`, d'où l'échec
   `dlltool could not create import library` sans MSYS2 dans le `PATH`.

   Si vous n'avez que l'environnement **ucrt64** de MSYS2
   (`mingw-w64-ucrt-x86_64-*`) et non `mingw64`, ses `dlltool`/`as` suffisent,
   mais il faut empêcher rustc d'utiliser le `gcc` ucrt64 comme linker : la
   bibliothèque standard de la cible `-gnu` est basée sur msvcrt, pas sur UCRT.
   On force donc le linker fourni par rustup :

   ```powershell
   $env:PATH = "C:\msys64\ucrt64\bin;$env:PATH"
   $lnk = "$(rustc +stable-x86_64-pc-windows-gnu --print sysroot)\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained\x86_64-w64-mingw32-gcc.exe"
   $env:RUSTFLAGS = "-Clinker=$lnk"
   cargo +stable-x86_64-pc-windows-gnu build --release
   ```

> Note : si `link.exe` échoue avec `extra operand ... Try 'link --help'`, c'est
> le `link.exe` de Git for Windows (`C:\Program Files\Git\usr\bin`) qui masque
> celui de MSVC dans le `PATH`. Compilez depuis une invite
> *Developer PowerShell for VS 2022*, ou retirez ce dossier du `PATH`.

## Compilation

```powershell
git clone <url> autoclicker
cd autoclicker
cargo build --release
```

Le binaire est produit dans `target\release\autoclicker.exe` (le profil release
active LTO et le strip des symboles).

Vérifications facultatives :

```powershell
cargo test      # tests unitaires de l'analyse des arguments
cargo clippy -- -D warnings
cargo fmt --check
```

## Exécution

```powershell
# 10 clics/s (défaut)
.\target\release\autoclicker.exe

# 25 clics/s — les trois formes sont équivalentes
.\target\release\autoclicker.exe 25
.\target\release\autoclicker.exe -c 25
.\target\release\autoclicker.exe --cps=25

# Aide
.\target\release\autoclicker.exe --help
```

Ou directement via Cargo :

```powershell
cargo run --release -- 25
```

Le programme démarre **en pause**. Placez le curseur où vous voulez, appuyez sur
**F6** pour lancer les clics, **F6** de nouveau pour suspendre, **F7** pour
quitter.

```
Autoclicker prêt — 25 clic(s)/s (période 40.000ms)
  F6 : activer / mettre en pause
  F7 : quitter
État initial : EN PAUSE
[F6] Clics ACTIFS
[F6] Clics EN PAUSE
[F7] Arrêt...
Terminé — 137 clic(s) envoyé(s).
```

Codes de sortie : `0` succès, `1` erreur Win32, `2` arguments invalides.

## Détails d'implémentation

- **Deux fils.** Le fil principal enregistre F6/F7 avec `RegisterHotKey` (drapeau
  `MOD_NOREPEAT`) puis se bloque dans `GetMessageW` ; le fil secondaire envoie
  les clics. Aucune scrutation de clavier (`GetAsyncKeyState`) n'est nécessaire.
- **Cadence sans dérive.** L'échéance du prochain clic est absolue
  (`Instant + période`) et non cumulée à partir des réveils réels. Si la machine
  ne tient pas la cadence, le retard est abandonné plutôt que rattrapé en rafale.
- **Reprise propre.** À la sortie de pause, le planning repart de l'instant
  courant : aucun paquet de clics « en retard » n'est envoyé d'un coup.
- **Attente découpée.** L'attente entre deux clics est tranchée à 250 ms max, ce
  qui borne le temps de réaction à F6/F7 même à 0,1 clic/s (période de 10 s).
  Aux cadences usuelles la période est plus courte qu'une tranche : aucun coût.
- **Repli de minuterie.** Sur un Windows antérieur à 10 1803 (pas de minuterie
  haute résolution), le programme retombe sur une minuterie classique et relève
  temporairement la résolution de l'horloge (`timeBeginPeriod(1)`, rendue par
  `timeEndPeriod` à la fermeture).
- **Nettoyage garanti.** Les raccourcis et le handle de minuterie sont libérés
  par des implémentations de `Drop`, y compris en cas d'erreur.

## Limites connues

- **Fenêtres élevées.** Windows (UIPI) interdit d'injecter des entrées vers une
  application lancée en administrateur depuis un processus non élevé :
  `SendInput` échoue avec « Accès refusé ». Lancez alors l'autoclicker lui-même
  en administrateur.
- **Anti-triche / anti-cheat.** L'injection d'entrées est détectée par la
  plupart des systèmes anti-triche ; réservez cet outil à vos propres
  applications, tests d'interface ou tâches répétitives légitimes.
- **Cadences très élevées.** Au-delà de quelques centaines de clics/s, c'est
  l'application cible (et non ce programme) qui devient le facteur limitant :
  elle agrège ou ignore les événements.

## Licence

MIT.
