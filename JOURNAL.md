# Aura — journal de dev

> Ce fichier est le point de reprise. Si le contexte est perdu, tout ce qu'il
> faut pour continuer est ici : décisions, pièges vérifiés sur la machine, et
> état d'avancement.

---

## 1. Objectif

Client Matrix en Rust, UI moderne et vim-like, intégré à Omarchy :
thème partagé, icône dans la bar avec compteur de non-lus, notifications.

## 2. Décisions validées (2026-10-05)

| Décision | Valeur |
|---|---|
| Périmètre du 1er milestone | Phases 0-4 d'un bloc (jusqu'à l'intégration Omarchy) |
| Homeserver | `matrix.org` uniquement |
| Comptes | Un seul compte par daemon |
| Point de départ | Scaffold : workspace + module de thème + shell ratatui |

## 3. Contraintes de la machine (vérifiées, ne pas redécouvrir)

### Omarchy 4.0.4

- **La bar est Quickshell/QML, PAS Waybar.** Aucun `waybar.json`, aucun
  `index.js`, aucune unit systemd pour les widgets. → Le widget de bar est
  **obligatoirement du QML**.
  - *Nuance : `/usr/share/omarchy/version` contient `4.0.0.alpha` alors que
    `omarchy version` affiche `4.0.4-1`. Le code QML inspecté est la référence.*
- **Plugin bar** : `~/.config/omarchy/plugins/<id>/manifest.json`,
  `"kinds": ["bar-widget"]`, `"entryPoints": { "barWidget": "Foo.qml" }`.
  - `BarWidget` de base fournit `barSize`, `vertical`, `setting(name, default)`.
    Un widget **doit** définir `implicitWidth`/`implicitHeight`.
  - Icônes : `Text { text: "\ue900"; fontFamily: "omarchy" }` (glyphees Nerd Font).
  - Clic : `WidgetButton { onPressed: function(b) }` (reçoit `Qt.MouseButton`),
    `onWheelMoved: function(delta)`, `bar.run("cmd")` = fire-and-forget `bash -lc`.
  - `bar` est une API **restreinte** (`PluginBarApi`) : lecture seule de
    `foreground`/`background`/`barSize`, plus `run()`, `showTooltip()`.
  - `barWidget.schema[]` n'est **que** de la métadonnée : aucun formulaire de
    réglages n'est généré. Écrire les défauts en QML.
  - Un plugin installé mais absent de `shell.json` **ne s'affiche jamais**.
  - Erreurs silencieuses à éviter : `kinds` mal orthographié ; chemins
    absolus ou `..` dans `entryPoints` (rejetés à la validation) ; `omarchy
    plugin add` exige une **URL git**, pas un dossier local.
  - État partagé entre widgets : kind `"service"` (un service QML chargé une fois).

- **Thème** :
  - Source canonique : `~/.local/state/omarchy/current/theme/colors.toml`
    — format **TOML**, table plate `clé = "valeur"`. **Pas** du JSON.
  - Thème actif (slug machine) : `~/.local/state/omarchy/current/theme.name`
  - Nom lisible : `omarchy theme current`
  - Résolveur officiel : `omarchy-theme-color --all` → `clé<TAB>valeur`,
    sortie **résolue** (couvre `color0..15`, les alias, et les shades dérivées).
    *Parsing trivial en Rust, et identique au shell.*
  - Variables de template (si on enregistrait un `.tpl`) : `{{ foreground }}`,
    `{{ accent }}`, `{{ color0 }}`… plus `_strip`, `_rgb`, et les fonctions
    `mix`, `hypr_gradient`, `gradient_start`, `shell_gradient`.
    Syntaxe `{{ x }}` — **pas** de `$foreground`.
  - Les apps pointent vers le fichier généré via un `include`
    (`~/.local/state/omarchy/current/theme/alacritty.toml`). C'est le motif
    d'intégration canonique d'Omarchy.

- **Détection de changement de thème : AUCUN signal disponible.**
  - Pas de systemd `.path`, pas de D-Bus, pas d'inotify fourni par Omarchy.
  - Le shell lui-même ne *watche* pas : `Color.qml` a `watchChanges: false`
    et reçoit la palette **poussée** par IPC (`applyTheme` base64).
  - `omarchy-theme-set` fait `rm -rf current/theme && mv next-theme current/theme`
    → **tout inotify posé dans `current/theme/` est détruit**.
  - **Stratégie retenue** : watcher le *répertoire stable* `current/`, filtrer
    sur `theme.name` (fichier régulier écrit en `O_TRUNC`, inode stable), puis
    relire `colors.toml`. Tolérer `ENOENT` (fenêtre entre le `rm` et le `mv`).
  - Repli possible : hook `~/.config/omarchy/hooks/theme-set.d/aura.hook`
    (poussé par `omarchy-theme-set` avec le slug).

- **Notifications** :
  - Le serveur est le shell Quickshell (pas mako — les versions récentes ont
    abandonné mako pour Quickshell ; `makoctl` n'est donc pas fiable).
  - Cible universelle : D-Bus `org.freedesktop.Notifications` → `notify-rust`
    marche avec n'importe quel daemon.
  - **Bonus important** : `/usr/bin/omarchy-notification-send` accepte
    `-g/--glyph` (glyphe Nerd Font) et `--exec <prog> [args…]` (action au clic),
    transmis via les hints D-Bus `omarchy-glyph` et `omarchy-exec-argv`.
    → C'est ce qui permet « clic sur la notif = ouvrir la room dans le TUI ».
  - Le script appelle `busctl --user call …Notify` directement, **pas**
    `notify-send`, pour éviter la réinterprétation d'argv.
  - `notify-rust` doit utiliser le feature **`z-with-tokio`**, pas le défaut
    (`z` → zbus avec `async-io`), sinon on mélange deux runtimes avec tokio.

- **Environnement** : `CaskaydiaMono Nerd Font` installé (Nerd Fonts OK),
  Hyprland, `rustc 1.99.0` stable, 7 plugins déjà installés dans
  `~/.config/omarchy/plugins/` (bon précédent pour le pattern `Process` +
  `SplitParser` : voir `navjbottomer.sysmon/Panel.qml`).

### Matrix / Rust (vérifié le 2026-10-05)

- `matrix-sdk` **0.19.1** (publié 2026-09-18), `matrix-sdk-ui` 0.19.1,
  `ruma` 0.17.0, `ruma-client-api` 0.25.0, `vodozemac` 0.11.1.
- MSRV 1.96, edition 2024. `ratatui` **0.30.2**, `crossterm` **0.29**.
- **`matrix-sdk-ui` est expérimental** → on construit la room list sur `EventCache`.

**Pièges d'API — tout ce qui suit est *faux* dans les tutos anciens :**

| Piège | API correcte |
|---|---|
| `Client::login(LoginInfo{..})` | supprimé en 0.9 → `client.matrix_auth().login_username(u, p)` |
| `ClientBuilder::device_id()` | déplacé sur `LoginBuilder` |
| `ClientBuilder::store_path()` | supprimé → `.sqlite_store(path, Option<&str>)` |
| `client.sync().start()` / `SyncHandle` | supprimé en 0.11 → `client.sync(SyncSettings)` |
| `sync_stream()` | c'est un `async fn` : `.await` puis `.next()` |
| crate `olm` | remplacée par **`vodozemac`** (`OlmMachine` reste le nom public) |
| `Room::unread_notifications()` | supprimé en 0.17 → `client.event_cache()` |
| `matrix-sdk-ui-room-list*` | consolidés dans `matrix-sdk-ui` (`RoomListService`) |
| re-export `OlmMachine` depuis `matrix_sdk_crypto` | supprimé en 0.13 → `client.encryption()` |
| feature `qrcode` | **pas** par défaut (docs.rs se trompe : c'est le feature `docsrs`) |
| `Room::send` | réel : `room.send(RoomMessageEventContent::text_plain(…))` |

**Points API confirmés pour la suite :**
- Login persistant : `.request_refresh_token()` — **off par défaut**, à activer
  sinon pas de re-login autonome après expiration du token.
- `sync()` ne retourne jamais : `tokio::select!` avec `ctrl_c()`.
  Alternative : `sync_with_callback(settings, ..)` → `LoopCtrl`, ideal pour un TUI.
- `SyncSettings::token(impl Into<SyncToken>)` existe toujours.
- `Encryption` : `wait_for_e2ee_initialization_tasks()` **obligatoire** avant tout
  appel crypto (sinon no-op silencieux). `cross_signing_status()`,
  `bootstrap_cross_signing(Option<AuthData>)` (gère l'UIAA en boucle).
  Les clés device sont uploadées **automatiquement** par le SDK — ne pas écrire
  de chemin d'upload manuel.
- **Cross-signing n'est PAS turnkey** : c'est le plus gros morceau du projet.
- Pas d'API publique d'**évaluation** des push rules (seulement de gestion :
  `set_room_notification_mode`, `add_keyword`, …). Il faut écrire son évaluateur
  au-dessus de `ruma_common::push::Ruleset` si on veut respecter le mute.
- Pas de client push-gateway dans le SDK → **inutile ici** : on est toujours
  connectés, on notifie depuis la boucle de sync.
- Pas de backend ratatui GPU maintenu (`ratatui-gpu`, `tui-wgpu`… n'existent pas).
  ratatui + crossterm est le bon choix.

---

## 4. Architecture

Raison du daemon : le store sqlite + l'Olm machine de `matrix-sdk` ne peuvent pas
avoir deux propriétaires. Un seul processus les possède, et il survit à la
fermeture du TUI — ce qui est exactement ce qu'exigent la bar et les notifs.

```
aura-daemon (Rust, headless — systemd --user)
├── Client matrix-sdk + sqlite store + vodozemac   ← propriétaire unique
├── sync() continu → compteurs non-lus par room
├── écrit ~/.local/state/aura/state.json (écriture in-place)
├── notifs via D-Bus + hints omarchy-glyph / omarchy-exec-argv
└── Unix socket $XDG_RUNTIME_DIR/aura.sock (JSON, newline-delimited)

aura (TUI — ratatui 0.30 + crossterm 0.29)
└── client IPC du daemon, ou `aura --standalone` en dev

~/.config/omarchy/plugins/aura.matrix/  (QML)
├── BarWidget.qml : icône + pilule de compteurs
└── Process + SplitParser → `aura status --stream` (JSON lignes)
```

Le TUI et la bar sont deux **clients** du même daemon.
Clic sur l'icône → `aura open <room_id>` → le daemon forwarde au TUI.

## 5. Décisions de conception

- **UX vim hybride** : composer toujours visible, modes partout ailleurs.
- **Keymap dans un fichier TOML**, override modal / insert / visual.
- **Rendu seulement sur événement** (pas de boucle 60 fps).
- `aura-theme` reste **sans ratatui** : le convertisseur vit dans `aura-tui`,
  ce qui garde le résolveur de palette testable hors terminal.

---

## 6. Roadmap

- [x] **Phase 0** — workspace cargo, module de thème, shell ratatui, config
  - [x] workspace 4 crates
  - [x] `color.rs` : parseur + mixage aligné sur `omarchy-theme-set-templates`
  - [x] `palette.rs` : parseur colors.toml + cascade de résolution
  - [x] `theme.rs` : struct sémantique
  - [x] `watcher.rs` : inotify sur `current/theme.name` + repli polling
  - [x] tests unitaires du résolveur (37)
  - [x] `aura-core` : état + protocole IPC + config (20 tests)
  - [x] `aura-tui` : shell thémé + keymap modal (46 tests)
  - [x] `aura-daemon` : stub + matrix-sdk 0.19 compile (2 tests)
  - [x] `keymap.toml` réellement chargé au démarrage
  - [x] prompt composer / `:` / `/` rendu avec curseur réel
- [x] **Phase 1** — daemon + login + sync + room list + timeline + mark-read
  - [x] `aura login/logout/doctor/status` dans `aura-cli` ; le TUI renommé `aura-tui`
  - [x] serveur Unix : snapshot à l'attachement, focus, open/mark-read/leave/resync/relogin
  - [x] publication de `status.json` déclenchée par les compteurs **et** par les changements d'état
  - [x] statut `connected: false` publié à l'arrêt du sync (une session morte ne doit pas laisser un badge vert)
  - [x] **résilience sync** : le daemon ne meurt plus sur un échec réseau — re-embrayage
    avec backoff (1 s → 30 s), `connected` basculé en honnête pendant le retry (voir 13)
  - [x] `Event::OpenRoom` : un clic dans la bar ramène le TUI sur la bonne room
  - [x] timeline réelle dans le TUI (`Message`, historique 500, scrollback, placeholder de déchiffrement)
  - [x] **envoi de messages** : `Command::Send` → `room.send()`, réponse `Event::Sent`, echo optimiste
  - [x] **backfill** : `Command::History` au premier clic sur une room vide, 50 lignes
    fusionnées par event-id (overlap `/sync`/`/messages`) et triées par timestamp
  - [x] **réactions reçues** : `Event::Reaction` plié dans la ligne cible, rendu
    groupé par clé (`👍 ×2`), file d'attente bornée pour une réaction arrivée avant
    son message
  - [x] **envoi de réaction** (daemon/wire) : `Command::React` →
    `room.send(ReactionEventContent)`, `Command::Redact` → `room.redact()`,
    clés vides/absurdes refusées avant le départ
  - [x] **déclencheur TUI** : curseur de message (`j`/`k` dans le timeline,
    épinglé dès le premier déplacement, suit la conversation sinon), `r` pose/
    retire la réaction 👍 sur le message pointé, la ligne choisie est surlignée
  - [x] **edits** : `m.replace` reconnu comme une *correction* et non comme une
    ligne ; `render_event` renvoie `Rendered::{Row,Edit,Reaction}` en une seule
    passe, `Event::Edit` réécrit le corps de la ligne cible, file d'attente bornée
    pour un edit arrivé avant son message
- [x] **Phase 2** — UX vim : keymap modal, motions, composer unicode, edit/reply/react/redact
  - [x] **motions** : `gg`/`G` et PageUp/PageDown déplacent le curseur, la vue le révèle
  - [x] **edit/reply/delete sur le curseur** : `e` édite, `R` répond, `d` supprime (rouge) ; `r` réagit
  - [x] **aide groupée par catégories** (Navigation / Messages / Composer / Recherche / Divers)
  - [x] **`aura` sans argument** ouvre le TUI (login d'abord si aucune session)
  - [x] **en-tête `@user:server`** + état de connexion explicite (connexion / synchro / live / erreur)
  - [x] **fond opaque** garanti même en thème personnalisé (test de non-régression)
  - [x] Phase 2 validée en réel sur matrix.org (voir 14)
- [ ] **Phase 3** — E2EE : chiffrement, cross-signing, déchiffrement, flow SasV1
- [x] **Phase 4** — Omarchy : plugin QML de bar
  - [x] `omarchy/aura.matrix/` : `BarWidget.qml`, `Panel.qml`, `RoomRow.qml`, `Model.js`, `manifest.json`
  - [x] badge (mentions > unreads), socket `Command::Open`, retry quand le daemon est absent
  - [x] `node tests/model.test.mjs` (10 tests) : parsing de `status.json`, fichier tronqué, champs absents
  - [ ] **notifs D-Bus** + hook `theme-set`
  - [ ] **installation réelle** dans `~/.config/omarchy/plugins/` (non écrite sans approbation)
- [ ] **Phase 5** — Polish : fuzzy, markdown, threads, `/` autocomplete, images

État vérifié : `cargo test --workspace` = **260 tests verts** (24 core, 65 daemon,
37 theme, 133 TUI, 1 watcher) ; `cargo clippy --workspace --all-targets` = **0
warning** ; `cargo fmt --all` appliqué. `node omarchy/aura.matrix/tests/model.test.mjs`
= 10 verts. `qmllint` : 35 avertissements, tous de la même classe que ceux des
plugins first-party (`Style.font.*` / `bar` en `QObject`).

Le vrai trafic Matrix est désormais validé (voir 6.1 et 14) : session restaurée,
sync jusqu'à l'état `live`, room list, ouverture d'une room, backfill sur
PageUp. Restent à valider en réel : l'envoi d'un message / d'une réaction, les
edits/replies, et l'E2EE (Phase 3).

### 6.1 Prochaine étape

Phase 2 est livrée et validée en réel. Ce qui reste :

1. **Valider en réel ce qui n'a été vu qu'en lecture.** Le sync, la room list,
   l'ouverture d'une room et le backfill sont confirmés contre matrix.org
   (`@nawalalao:matrix.org`). Pas encore exercés en vrai : envoi d'un message,
   réaction, edit, reply, delete, et le comportement sur un réveil réseau.
   `aura doctor` / `aura status` restent les outils de contrôle.
2. **Phase 3 — E2EE.** Chiffrement, cross-signing, déchiffrement réel, flow
   SasV1. C'est le gros morceau restant avant que le client serve à autre chose
   que les rooms publiques.
3. **Phase 4, reste** : notifications D-Bus + hook `theme-set`, et l'installation
   réelle du plugin dans `~/.config/omarchy/plugins/` (à ne pas écrire sans
   approbation).

Phase 5 (fuzzy, markdown, threads, `/` autocomplete, images) reste entière.

### 6.2 Bugs trouvés et corrigés en Phase 0 (à ne pas rejouer)

Conséquence du fait que `Keymap` était un simple `HashMap` : **le tableau de
bindings pouvait être cohérent et mort**. Trois défauts de cette classe ont passé
la compilation et étaient invisibles sans lancer le binaire.

1. **Bindings inatteignables.** Les défauts écrivaient `Key::Named("ctrl-d")`,
   `Key::Named("ctrl-u")`, `Key::Named("ctrl-r")`, `Key::Named("ctrl-w")` et
   `Key::Named("slash")`, alors que `translate()` ne produit que
   `Key::Modified{modifier:"ctrl",…}` et `Key::Char('/')`. Ces touches
   n'existaient qu'à l'écran dans le popup d'aide.
   *Garde-fou :* `every_default_binding_is_reachable_from_a_real_key_event`
   rejoue chaque binding à travers un vrai `KeyEvent` crossterm.
2. **Aucune touche de sortie.** `q` n'était lié nulle part : le TUI ne pouvait
   être quitté qu'avec Ctrl-c.
3. **`i` n'entrait pas en Insert.** `Action::Insert` réaffectait `mode = Normal`,
   donc taper dans le composer déclenchait les bindings de navigation au lieu
   d'insérer du texte. `pane`, `mode` et la cible du curseur étaient désaccordés
   (le composer n'était même pas rendu).

Autres corrigés au passage : `PageUp` incrémentait le scrollback au lieu de le
décrémenter, `g` et `G` faisaient la même chose, `Esc` ne fermait pas la
recherche `/`, Backspace ne supprimait rien, le `keymap.toml` n'était jamais lu,
la ligne `:` s'affichait deux fois, `XDG_STATE_HOME` cassait la détection de
thème (voir 6.3).

### 6.3 Piège vérifié : `XDG_STATE_HOME` cassait le thème

`resolve_state_dir` faisait
`dirs_state_dir().join(".local/state/omarchy/current")` alors que
`XDG_STATE_HOME` **est déjà** le répertoire d'état. Résultat sur cette machine :

```
/home/nawalalao/.local/state/.local/state/omarchy/current   ← inexistant
```

Le daemon journalisait `no active Omarchy theme found` alors que le thème
`hackerman` était perfectly installed. Le bug n'apparaissait qu'avec
`XDG_STATE_HOME` défini — donc pas du tout dans les tests. Corrigé et couvert par
`xdg_state_home_and_home_resolve_to_the_same_directory`, qui compare les deux
branches sans toucher à l'environnement.

### 6.4 Vérification manuelle du TUI

`script -qec` ne suffit pas : sans tty, la taille est 0×0 et le test ne prouve
rien. Utiliser un vrai pty :

```bash
cargo build -p aura-tui
python3 - <<'PY'
import fcntl, os, pty, select, struct, termios, time
pid, fd = pty.fork()
if pid == 0:
    os.environ["TERM"] = "xterm-256color"
    os.execv("./target/debug/aura", ["aura"])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
time.sleep(1.5)
os.write(fd, b"i")            # entrer dans le composer
for c in b"bonjour": os.write(fd, bytes([c])); time.sleep(0.05)
os.write(fd, b"\x1b?q")       # fermer, aide, quitter
print(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
PY
```

Un code de sortie 0 après `q` est la preuve que la touche de sortie existe
vraiment — c'est le test qui a débusqué le bug 2 ci-dessus.

## 7. Risques / limites connues

1. **Churn API matrix-sdk** → résolu. Toutes les dépendances sont épinglées avec
   `=` sur la version réellement résolue et testée (`matrix-sdk =0.19.1`,
   `tokio =1.53.2`, `anyhow =1.0.104`, `serde =1.0.229`, `serde_json =1.0.151`,
   `ratatui =0.30.2`, `crossterm =0.29.0`, `notify =8.2.0`). Épingler sur le
   minimum écrit à la main est un piège : `tokio = "=1.48"` est insatisfiable,
   matrix-sdk exige `^1.53.1`. Toujours lire `Cargo.lock` avant d'épingler.
2. **Cross-signing** : l'orchestration est à écrire, le SDK ne fait rien tout seul.
3. **IME dans un TUI** : pas d'UI de candidats (chinois/japonais). Saisie Latin,
   français et kana direct OK ; les langues CJK seront limitées.
   Nécessite `unicode-width` + `unicode-segmentation` (largeurs CJK, emoji).
4. `aura-theme` doit surveiller `current/theme.name` et **jamais**
   `current/theme/colors.toml` (répertoire détruit à chaque changement).
5. Le `shell.json` d'Omarchy **ne fusionne pas** : il est canonique s'il existe,
   et `/usr/share/omarchy/config/omarchy/shell.json` n'est qu'un défaut.
   Ne pas le supprimer accidentellement.
# Phase 1 — session, sync et publication de status

## 8. Ce qui est en place

- `aura_core::session_path()` + `StatePaths.session` : `session.json` en `0600`,
  écrit par `aura login`, jamais par le daemon.
- `session::{load_session, save_session, forget_session, restore, login}`.
  `login` demande le refresh token (`request_refresh_token`), sinon le SDK le
  jette et la session devient inexpirable.
- `messages.rs` : `render_event` → `Rendered::{Row, Edit, Reaction}`, une seule
  désérialisation pour les trois formes qu'un événement peut prendre.
- `rooms.rs` : `collect_facts` lit le SDK, `summarise` applique les règles de tri
  et de plafonnement, `build_status` produit le `Status` publié.
- `sync.rs` : boucle `/sync` + publication conditionnelle du `status.json`.
- `main.rs` démarre la boucle ; sans session il échoue avec un message actionnable
  au lieu de demander un mot de passe.

## 9. Trois fautes d'API matrix-sdk qui ont coûté du temps

Toutes trouvées en lisant le source de `matrix-sdk` / `ruma`, pas la documentation.

1. **`SyncResponse.rooms.joined[*].timeline.events` est déjà `Vec<TimelineEvent>`
   déchiffré**, pas des événements bruts. Supposer le contraire fait passer par
   l'event cache, qui demande un `subscribe()` et des verrous — inutile ici.
   Le preview de la room list vient de `Room::latest_event()`, qui renvoie un
   `LatestEventValue::Remote(TimelineEvent)`.

2. **`AnySyncMessageLikeEvent::RoomMessage` contient un `SyncMessageLikeEvent<C>`**,
   c'est-à-dire un enum à deux variantes (`Original` / `Redacted`). `sender`,
   `event_id` et `origin_server_ts` sont des **champs** de
   `OriginalSyncMessageLikeEvent`, pas des méthodes, et `content.relates_to` est
   inaccessible tant qu'on n'a pas déballé le wrapper.

3. **Une réaction n'est pas une relation de message.** `Relation` n'a que
   `Reply`, `Replacement` et `Thread` ; `m.reaction` est son propre type
   d'événement (`AnySyncMessageLikeEvent::Reaction`). Écrire
   `Relation::Annotation` ne compile pas.

Corollaire : `ruma` est atteint par le re-export de `matrix_sdk::ruma`, jamais
en dépendance directe. Une seconde copie de ruma dans le graphe produit des
types qui ont l'air identiques et ne s'unifient pas.

## 10. Décisions de conception

- **Le mute bat la mention.** Le tri commence par la dépriorisation, avant les
  mentions. Une room mutée qui vous mentionne resterait sinon épinglée en haut de
  la liste, exactement ce que le mute sert à éviter. La room reste visible et
  garde ses compteurs : couler n'est pas cacher.
- **Les rooms mutées gardent leurs compteurs.** `muting_beats_a_mention` vérifie
  les deux propriétés, sinon le test ne prouve rien.
- **Publication déclenchée, pas périodique.** La boucle `/sync` ne fait que
  `mark_dirty()` ; une tâche séparée reconstruit. Reconstruire exige de lire
  membres et heroes par room : à chaque réponse de sync, un compte passif
  deviendrait du trafic base permanent. `Notify` garde un permis, donc un
  changement arrivé pendant la reconstruction n'est pas perdu.
- **Pas d'écriture si rien ne change.** `status == previous` court-circuite :
  le widget QML surveille le fichier et une écriture inutile relance un rendu.
- **`MutexGuard` jamais tenu à travers un `await`.** Ce n'est pas `Send`. L'activity
  est clonée avant la boucle de lecture des rooms.
- **Poisoning récupéré, pas propagé.** Un `Mutex` standard ne protège que des
  timestamps en cache : une panique dans une tâche sans rapport ne doit pas
  arrêter le sync.
- **Le buffer d'événements est borné, et perd le vieux.** Un TUI coincé ne peut
  pas faire grossir le daemon sans limite. Perdre les messages récents serait
  pire : une room active cesserait silencieusement de se mettre à jour.
- **Les événements indéchiffrables ont une ligne.** « ⚠ cannot decrypt: room key
  not received yet » honnête vaut mieux qu'une room qui a l'air vide.
  `UnableToDecryptReason` dérive `Debug` mais pas `Display`, donc le mapper
  traduit les cas actionnables et ne laisse fuir aucun nom de variante.

## 11. Tests

Recompte vérifié le 2026-10-06 : `cargo test --workspace` → **243 verts** (24 core,
64 daemon, 37 theme, 117 TUI, 1 watcher), `cargo clippy --workspace --all-targets`
→ 0 warning.

Les tests de `server.rs` ne compilaient pas du tout avant cette date — voir 12.

Ce que les tests refusent de laisser passer, et qui serait invisible à l'œil :

- une room mutée qui remonte grâce à une mention ;
- un `origin_server_ts` aberrant qui ferait passer une room en tête de liste ;
- un TUI lent qui perdrait les messages récents au lieu des vieux ;
- un avertissement de déchiffrement qui afficherait `MissingMegolmSession { .. }` ;
- un message vide qui deviendrait une ligne de timeline ;
- une édition (`m.replace`) qui redeviendrait une *seconde* ligne du même auteur.

## 12. Piège : `cargo test` ≠ « le code compile » (corrigé le 2026-10-06)

Les tests de `aura-daemon` ne compilaient pas. Cinq erreurs, toutes dans le
module `#[cfg(test)]` de `server.rs`, donc **`cargo build` les cachait
parfaitement** et le binaire produit était sain. Aucun commit n'a jamais eu une
suite verte.

Quatre défauts, dont trois sont de la même famille — l'API a changé sous un test
qui n'avait pas été recompilé :

1. **`Client::builder().server_name(...)`** prend un `&ServerName`. En
   ruma-common 0.20, `ServerName` est un `str` newtype : ni `Sized`, ni
   `From<String>`, ni `From<&str>`. Le `.into()` du test ne pouvait rien produire.
   Corrigé par `server_name_or_homeserver_url("matrix.org")`, qui prend un
   `impl AsRef<str>` et accepte aussi une URL — c'est l'API que le daemon utilise
   déjà. *À retenir :* `ruma` n'a pas de conversion `From<String>` implicite,
   c'est une API `TryFrom<&str>` à la `strum`/`unsize`.
2. **`match read` non exhaustif** sur `timeout(.., read_line(..))` : le cas
   `Ok(Err(_))` (I/O cassé pendant l'attente) n'était pas traité. Corrigé par un
   `panic!` explicite : un vrai échec I/O sur un socket vivant ne doit pas se
   déguiser en « le daemon n'a rien envoyé », sinon le test d'absence de fuite
   passe pour la mauvaise raison.
3. **`.expect()` en double** : l'`async` block de connexion faisait déjà
   `.expect("client connects")`, et le `join!` en refaisait un autre. Le second
   ne compile pas car `asker` est déjà un `UnixStream`.
4. **`tokio::spawn` ne garantit pas que la tâche a tourné.** Une fois compilé, le
   test a échoué en `ENOENT` sur `connect` : le test battait le `bind` du daemon.
   Corrigé par `connect_when_listening`, qui réessaie brièvement. Ce n'est pas un
   pansement : l'apparition du socket *est* le signal de prêt du daemon.

Corollaire général : **`cargo build` ne prouve rien sur les tests.** Un crate dont
la lib compile peut avoir un `#[cfg(test)]` mort depuis des semaines. La commande
unique à retenir est `cargo test --workspace`, jamais `cargo build`.

Le test réparé est `a_snapshot_request_reaches_only_the_client_that_asked` : il
vérifie qu'une requête de snapshot n'est pas diffusée à un second client attaché,
avec un timeout de 400 ms comme assertion. C'est le test le plus intéressant du
fichier, parce qu'un snapshot contient `active_room` — une fuite_sync
mettrait deux TUIs monitors sur la même room.

## 13. Piège : matrix.org timeout sur le premier `/sync` (corrigé le 2026-10-06)

Premier vrai sync après login : le daemon est mort sur
`error decoding response body ... operation timed out`, après ~30 s.

Cause vérifiée dans matrix-sdk 0.19.1 : `DEFAULT_REQUEST_TIMEOUT = 30 s` est le
timeout *de base* du client (requêtes comme login, `GET /rooms`, etc.). Pour
`/sync`, le SDK fait `base (30 s) + timeout de SyncSettings (30 s) = 60 s`.
Le premier `full_state` sur un compte actif a mis **~90 s** à répondre sur
matrix.org → le budget de 60 s était dépassé → le SDK rendait l'erreur et le
daemon, qui propageait l'erreur de `sync::run`, sortait.

Ce n'est pas un timeout réseau au sens strict : c'est la taille de l'état
initial qui dépasse le budget du client. Corrections :

1. **`build_client`** pose `.request_config(RequestConfig::new()
   .timeout(120 s).read_timeout(300 s))` — le sync passe à 150 s par requête.
2. **`sync::run` ne meurt plus.** Il re-embraye `sync_with_callback` avec un
   backoff 1 s → 30 s (plafonné). Le premier sync demande `full_state(true)`,
   les reconnexions reprennent le token stocké et ne répètent pas ce coût, et
   `ignore_timeout_on_first_sync(true)` fait répondre le serveur immédiatement.
3. **`connected` devient honnête pendant une panne.** `build_status` prend
   maintenant le drapeau du loop (`Shared::is_connected`), basculé à `false`
   dès qu'un sync s'arrête et `true` à la première réponse : un backoff ne
   laisse plus un badge vert mensonger (principe déjà posé en Phase 1, désormais
   vérifié aussi pour une *reconnexion en cours*).

Vérifié en réel : sync initial ~90 s, `connected` reste `false` tout du long puis
passe `true` (révision 2), le daemon reste vivant. Aucun test unitaire ne couvre
le réseau ; la logique du drapeau est couverte par `absorb`/`publish_once`.

Instalé pour de vrai dans `~/.local/bin` (binaires debug, `strip` → 38 + 53 +
3 Mo) : `aura`, `aura-daemon`, `aura-tui`. `aura login` marche donc de partout,
mais phase d'installation Omarchy (Phase 4) reste à faire par ailleurs.

## 14. Piège : `aura-tui` nu n'ouvrait aucun socket (corrigé le 2026-10-06)

Premier test live de la Phase 2 : daemon lancé, `aura doctor` vert, `phase:
live`, 11 rooms dans `status.json` — et pourtant le TUI affichait
`connecting…`, « no rooms », et l'identité par défaut `aura` au lieu de
`@nawalalao:matrix.org`.

Le TUI paraissait bien connecté (`ss -x` montrait une socket `ESTAB` vers
`aura.sock`). En fait non : ce `ESTAB` était un processus `aura-tui` resté d'une
session précédente mal tuée, pas le binaire courant. Le binaire fraîchement
construit, lui, ne se connectait pas du tout.

**Cause.** `Options` dérivait `Default`, donc `follow` valait `false` par
défaut ; seul `--no-follow` le touchait, et rien ne le passait jamais à `true`.
Or `run` choisit le client ainsi :

```rust
let (client, incoming) = if options.follow { Client::connect(socket) } else { Client::detached() };
```

Comme aucun argument ne met `follow` à `true`, le compilateur **prouve la branche
`Client::connect` morte et la supprime** (DCE), avec `pump`, `serve`,
`deliver` et tous leurs littéraux. Un `aura-tui` nu utilise donc toujours
`Client::detached()` : pas de socket, aucun snapshot, l'en-tête figé sur
« connecting… ». `--preview` n'aidait pas non plus : il ne touchait pas
`follow`, donc il ne pouvait pas non plus « prendre le relais » comme
l'annonce l'usage.

**Le diagnostic a été trompeur** parce que le binaire *demande* à compiler :
`cargo build` réussit, les tests passent (`detached()`/`recording()` couvrent
toute la logique), et le code de connexion a bel et bien existé dans les
commits. La preuve qu'il était supprimé :

```
$ nm -C target/debug/aura-tui | grep -c 'client::serve'   # 0
$ grep -a -o 'daemon closed the socket' target/debug/aura-tui   # rien
```

alors que `grep` sur `ui.rs` (`connecting…`) trouvait bien son littéral. Un
binaire sans le littéral `daemon closed the socket` ne contient pas `serve` :
le linker l'a retiré comme du code mort.

**Correction** : `impl Default for Options` explicite, `follow: true`. Un
`aura-tui` nu est un client ; seul `--no-follow` demande le fixture intouchable.
Test de régression `a_plain_launch_follows_the_daemon`.

**Leçon à retenir** : quand un comportement runtime « impossible » survit à
`cargo build` et aux tests, chercher du **code mort éliminé par le compilateur**
(un drapeau toujours faux, un `cfg` jamais actif). Le symptôme est un littéral
ou un symbole absent du binaire (`nm`, `grep -a`), pas une erreur de build.

**Vérifié en réel après correction** (daemon + TUI, matrix.org) : l'en-tête
affiche `@nawalalao:matrix.org` + nom de room + `connected`, les 11 rooms se
chargent, `Tab` change de room, `Enter` ouvre `#test:matrix.org`, PageUp
remonte l'historique, l'aide groupée s'affiche. Le cycle de phase du daemon
est confirmé : `syncing` (~70 s) → `live`, `connected` qui suit.
