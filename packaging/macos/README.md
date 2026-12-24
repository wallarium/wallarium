# macOS (Apple Silicon): бета для тестера

Руководство по самостоятельной установке и проверке движка на Mac.
**Это бета, на Mac её ни разу не собирали и не запускали**: код macOS проверен только
проверкой типов под `aarch64-apple-darwin` и тестами чистой логики на Linux, скрипты —
тестом с заглушками (`tools/tests/test_macos_install.py`). Сломаться может что угодно,
начиная со сборки; это ожидаемо, нужен отчёт.

## Путь тестера

### 1. Что нужно

- Mac на Apple Silicon (arm64), macOS 14 или новее.
- Xcode Command Line Tools: `xcode-select --install`.
- Rust через rustup (<https://rustup.rs>); Rust из Homebrew не подходит. Нужную версию
  rustup скачает сам при первой сборке.
- Только для видео-обоев: `ffmpeg` и `ffprobe` владельца root в `/usr/local/bin`
  (как поставить — [Видео](#видео)). Без них сцены работают, видео отказывает.
- Обои: каталог проекта Wallpaper Engine (`project.json` и `scene.pkg` или `scene.json`);
  для многих сцен ещё общий каталог `assets` из установки Wallpaper Engine. Держите их
  вне `~/Desktop`, `~/Documents`, `~/Downloads` и iCloud, например в `~/Wallpapers`
  ([почему](#где-держать-обои)).

### 2. Исходники

Склонируйте репозиторий, доступ к которому вам дали, в домашний каталог (не в
`~/Desktop`/`~/Documents`):

```sh
git clone <адрес репозитория> ~/src/wallarium
cd ~/src/wallarium
```

### 3. Установка

```sh
packaging/macos/install.sh
```

Скрипт проверяет систему, собирает release-сборку (первая — долго), ставит бинари в
`~/Applications/Wallarium/bin/` и запускает службу (LaunchAgent с manager).
Обои выбираются в окне выбора:

```sh
~/Applications/Wallarium/bin/wallarium-picker
```

Повторный `install.sh` пересобирает, останавливает службу, заменяет бинари и запускает снова.

### 4. Первый запуск

Отмечайте, что прошло, и сохраняйте вывод того, что нет. Подробный список с ожидаемыми
текстами — [ниже](#подробный-чек-лист).

1. `install.sh` дошёл до «started local.wallarium.manager». Упала сборка —
   пришлите полный вывод, дальше не идите.
2. Служба запущена: `launchctl print gui/$(id -u)/local.wallarium.manager`
   показывает `state = running`.
3. Пробное окно без службы ([разовый запуск](#разовый-запуск-без-службы)): `preview` —
   окно с анимацией, не чёрное.
4. Окно выбора видит экраны; выбранные обои появляются на столе под иконками Finder,
   клики по столу проходят.
5. Смена обоев несколько раз подряд; видео-обои (если стоит ffmpeg).
6. Выйти из системы и войти — обои на месте.
7. Второй монитор (если есть), смена разрешения, сон и пробуждение.

### 5. Что прислать

Приложите вывод команд и файлы к отчёту.
Имя пользователя в путях замените на `<user>`.

```sh
sw_vers; uname -m; sysctl -n hw.model
git rev-parse HEAD; cat ~/Applications/Wallarium/release.json
launchctl print gui/$(id -u)/local.wallarium.manager
tail -n 300 ~/Library/Logs/wallarium/engine.err.log ~/Library/Logs/wallarium/engine.out.log
ls -t ~/Library/Logs/DiagnosticReports/ | grep -iE 'wallarium|wlr-' | head
log show --last 30m --style compact \
  --predicate 'process BEGINSWITH "wallarium" OR process BEGINSWITH "wlr-" OR sender == "Sandbox"'
```

Плюс: полный вывод упавшей команды (`install.sh`, `preview`, окна выбора из терминала),
последний `.ips` из `~/Library/Logs/DiagnosticReports/` с именем `wallarium`,
`wlr-shader-worker` или `wlr-script-worker`, номер шага, где сломалось, и скриншот, если
дело в картинке.

### 6. Удаление

```sh
packaging/macos/uninstall.sh --purge   # служба, бинари, логи, настройки, кэш
```

Без `--purge` логи, сохранённые назначения и настройки окна остаются.

### 7. Что в бете не работает

Это не ошибки, присылать не нужно (кроме случая, когда отказ выглядит иначе):

- **Web-обои** — отказ «Web wallpapers are not supported on macos: there is no isolated
  browser runtime (Linux only)».
- **Звук и аудиореактивность** — обои идут без звука, при старте печатается «sound: no
  native audio backend on macos; …».
- **Мышь и параллакс**: окно обоев пропускает клики, курсор обои не видят.
- **Shared** (одни обои на несколько экранов) — отказ «managed shared group requires
  verified delegated-v1 ownership». Отдельные обои на каждом экране — можно.
- **Восстановление после падения**: служба поднимает manager снова, но он начинает с
  сохранённых назначений, а не с состояния до падения.
- **Пауза по блокировке, простою и батарее**: на macOS этих сигналов нет, обои не
  встают на паузу сами.
- **Значок в строке меню**: код написан, но `install.sh` его не собирает и не ставит;
  строка «Значок в трее доступен» в настройках окна выбора на macOS этого не учитывает.
  Проверка ручной сборки описана в [чек-листе](#подробный-чек-лист).
- **Intel Mac и Rosetta** (`uname -m` = `x86_64`) — установщик отказывает.

## Подробности

### Разовый запуск без службы

Проверить обои без manager (каталоги — свои):

```sh
B=~/Applications/Wallarium/bin
P=~/Wallpapers/<проект>; A=~/Wallpapers/assets
W="--shader-worker $B/wlr-shader-worker --script-worker $B/wlr-script-worker"
"$B/wallarium" inspect "$P" --assets "$A"                  # разбор без GPU
"$B/wallarium" preview "$P" --assets "$A" --duration 20 $W  # окно
"$B/wallarium" background "$P" --assets "$A" --monitor "Built-in Retina Display" --duration 60 $W
```

Имя экрана — как в «Системные настройки → Дисплеи», на языке системы (в русской
macOS встроенный экран называется «Встроенный дисплей Retina»). У двух одинаковых
мониторов имя дополняется номером: `DELL U2720Q #7`. Списка экранов в CLI на macOS нет:
неверное имя даёт только `OutputUnavailable`.

### Где держать обои

macOS спрашивает разрешение на `~/Desktop`, `~/Documents`, `~/Downloads` и iCloud, а
агент без окна получает молчаливый отказ. Разрешение к тому же привязано к подписи, а
ad-hoc подпись меняется с каждой сборкой. Каталог обоев Steam окно выбора ищет в
`~/Library/Application Support/Steam`.

### Как устроена служба

Manager на macOS — обычный `manager serve` без owned-режима (решение
`platform/macos-manager`). LaunchAgent `local.wallarium.manager` запускает лаунчер
`bin/wallarium-session` (решение `packaging/macos-install-manager-agent`): он создаёт
**новый** каталог состояния `$TMPDIR/wallarium-store/XXXXXXXX` на каждый запуск (прежние удаляет) и
запускает `wallarium manager serve --state-dir <он> --intent-dir ~/Library/Application
Support/wallarium/manager`. Так manager после падения стартует чисто: на macOS
нет службы, которая доказала бы, что процессы упавшего manager'а завершились, а его
worker'ы останавливаются сами, увидев выход родителя. Отсюда и ограничения: Shared
закрыт (нужен owned-режим), состояние до падения не восстанавливается. Обои и настройки служба берёт из
`~/Library/Application Support/wallarium/config.toml`: ни установка, ни обычное удаление его не меняют. Окно выбора и команды
`wallarium manager …` находят manager по ссылке `$TMPDIR/wallarium/manager.sock`.

Что делает `install.sh` по порядку: проверка системы (macOS 14+, arm64, CLT, rustup; о
ffmpeg — только предупреждение) → проверка прав каталогов на пути установки →
`cargo build --release --locked` (`wallarium`, `wlr-shader-worker`,
`wlr-script-worker`, `wallarium-picker`) → проверка, что это
arm64 Mach-O → копия во временный каталог, `codesign --force --sign -` каждого, лаунчер,
снятие карантина → `launchctl bootout` агента → замена `bin` целиком →
`install.json` (`service_unit` — метка агента, пути worker'ов) → plist → `launchctl bootstrap gui/$UID`.
`wallarium-tray` в этот список не входит.

### Где что лежит

| Что | Где |
|---|---|
| Бинари | `~/Applications/Wallarium/bin/` |
| Какая сборка установлена (коммит, время) | `~/Applications/Wallarium/release.json` (`wallarium --version` нет) |
| LaunchAgent | `~/Library/LaunchAgents/local.wallarium.manager.plist` |
| Лаунчер агента | `~/Applications/Wallarium/bin/wallarium-session` |
| Состояние manager'а (на запуск) | `$TMPDIR/wallarium-store/XXXXXXXX/` (сокет `manager.sock`, `manager.json`) |
| Ссылка для окна выбора и команд | `$TMPDIR/wallarium/manager.sock` |
| Логи службы | `~/Library/Logs/wallarium/engine.out.log`, `engine.err.log` (прошлый запуск — `.1`) |
| Журнал окна выбора | своего файла нет: stderr терминала, из которого оно запущено |
| Отчёты о падениях | `~/Library/Logs/DiagnosticReports/<процесс>-*.ips` |
| install.json | `~/.local/share/wallarium/install.json` |
| Виденные мониторы и что остановлено (`--intent-dir`) | `~/Library/Application Support/wallarium/manager/` |
| Настройки человека | `~/Library/Application Support/wallarium/config.toml` |
| Кэш окна выбора | `~/Library/Caches/wallarium/gui/` |

Логи не ротируются, кроме сдвига в `.1` при каждой установке. `uninstall.sh` без `--purge`
удаляет агент, бинари, `install.json` и `$TMPDIR/wallarium-store`; `--purge` — ещё
`~/Library/Logs/wallarium`, `~/Library/Application Support/wallarium` и
`~/Library/Caches/wallarium`.

### Управление службой

```sh
S=gui/$(id -u)/local.wallarium.manager
launchctl print "$S"                     # состояние, pid, last exit code, пути логов
launchctl kickstart -k "$S"              # перезапустить
launchctl bootout "$S"                   # остановить до следующего входа или bootstrap
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.wallarium.manager.plist
~/Applications/Wallarium/bin/wallarium manager status
```

Остановку (`bootout`) manager отрабатывает как SIGTERM: гасит worker'ы и выходит; launchd
ждёт до 30 с (`ExitTimeOut`), потом SIGKILL. Агент перезапускается после падения (не чаще
раза в 10 с) и не перезапускается после выхода с кодом 0. Отключить автозапуск насовсем:
`bootout` и удалить plist (или `uninstall.sh`).

### Почему такая раскладка

Движок запускает worker'ы шейдеров и скриптов только по доверенному пути
(`TrustedExecutable::verify_owned` в `crates/wlr-host-env/src/executable.rs`, решение
`platform/macos-worker-path-trust`): сам файл и **каждый каталог от `/`** принадлежат root
или вам и не доступны на запись группе и остальным (мировая запись допустима только со
sticky-битом). `/Users/<имя>` и `~/Applications` по умолчанию такими и являются; каталоги
установки создаются с `0755`, бинари — `0755`. Homebrew (`/opt/homebrew`) и `/Applications`
(запись группы admin) правило не проходят. Если `install.sh` пишет «writable by group or
others» или «belongs to another user», исправьте права названного каталога
(`chmod go-w …`), а не правило. Путь без пробелов — меньше ошибок в командах и в
профиле Seatbelt. Подробно и отвергнутые варианты — решение `packaging/macos-install-script`.

### Ограничения подробно

- **Не проверено на железе** ничего: ни сборка с линковкой, ни запуск.
- **Manager без owned-режима**: Shared закрыт, восстановления после падения нет (см.
  [Как устроена служба](#как-устроена-служба)).
- **Значок в строке меню** (`NSStatusItem`, решения `platform/macos-tray-status-item`,
  `platform/macos-tray-service-items`): код в `crates/wlr-gui/src/bin/wallarium-tray/macos.rs`
  и `menu_bar.rs` есть, `install.sh` его не собирает и не ставит.
- **Web**: браузерный runtime (CEF) есть только на Linux (решение
  `platform/macos-web-unsupported-module`).
- **Звук**: у wlr-audio нет backend для macOS (только PulseAudio на Linux; решение
  `platform/macos-scene-without-sound`). `--audio-volume` больше 0 не ломает запуск, явный
  `--audio-source` — ошибка старта; manager не хостит звук worker'а.
- **Ввод указателя**: окно обоев пропускает клики и не получает событий указателя; сцена,
  которой он нужен, идёт без него (в журнале «surface-local pointer input is not implemented»).
- **Сигналы стола**: блокировка, простой, батарея и раскладка окон compositor'а есть только
  на Linux; на macOS эти причины паузы не ставятся.
- **Шрифты**: `systemfont_*` ищутся в `/System/Library/Fonts` (с `Supplemental`) и
  `/Library/Fonts`, не в `~/Library/Fonts` (решение `platform/system-font-roots-macos`).
  Оригиналы Arial, Times New Roman, Courier New, Georgia, Verdana, Tahoma, Trebuchet MS там
  есть; Segoe UI и Calibri заменяются Arial, Cambria — Georgia, Consolas — Courier New
  (похожие, метрики другие).
- **Видео**: только программное декодирование (аппаратное, VA-API, — только Linux) и только
  root-овый ffmpeg, см. ниже.
- Только arm64; Intel Mac и Rosetta-терминал (`uname -m` = `x86_64`) — отказ.

### Видео

Движок доверяет только `ffmpeg`/`ffprobe` владельца root в `/usr/bin`, `/bin`,
`/usr/local/bin`, `/usr/sbin`, `/sbin`, `/usr/local/sbin` (решения
`platform/trusted-external-tool`, `platform/macos-rule-610-unchanged`); ffmpeg из Homebrew
принадлежит пользователю и отвергается. Вариант: статические arm64-сборки `ffmpeg` и
`ffprobe`, установленные `sudo install -o root -g wheel -m 0755 ffmpeg ffprobe /usr/local/bin/`.
`install.sh` пишет, нашёл ли он подходящий ffmpeg. Ослаблять правило в коде нельзя.

### Подробный чек-лист

Сначала — две проверки, где код, написанный без Mac, вероятнее всего сломается (внешнее
ревью 2026-11-23); их вывод присылайте в первую очередь:

- **Metal и первый кадр**: `preview` и `background` показывают первый кадр, а не чёрное окно; в
  логе нет ошибок создания surface.
- **Оба worker'а под Seatbelt**: сцена с шейдерами и сцена со SceneScript идут при включённой
  песочнице (п. 4–5 ниже); `log stream --predicate 'sender=="Sandbox"'` — какие `deny` пришли,
  в том числе `sysctl-read` (список имён сужен вслепую).

1. **Сборка** `install.sh`. Ошибки линковки (objc2, Metal, libsandbox) — первый пункт разбора.
2. **Окно** `preview`: окно с заголовком, кадры идут, закрытие кнопкой — выход.
3. **Фон** `background --duration 60`:
   - в выводе «sound: no native audio backend on macos»;
   - обои под иконками Finder, над системными обоями; нет значка в Dock и меню;
   - клики по столу проходят; Cmd-Tab и Mission Control окно не показывают; окно на всех Spaces;
   - нет «display link did not fire» (иначе ~1 кадр/с);
   - `--fps 30` на 60/120 Гц — ровно; на статичных обоях в Activity Monitor энергия около нуля;
   - полноэкранное приложение на том же экране — обои не поверх; смена разрешения — резко;
   - Cmd-Shift-3 — обои на снимке; отключение монитора — «AppKit screen … disappeared»,
     подключение — обои снова.
4. **Worker'ы**: сцена с шейдерами и сцена со SceneScript показываются. Ошибки шва:
   «must be an explicit trusted native executable» (проверить `xxd -l4` бинаря: `cffaedfe`),
   «Untrusted» (права каталога на пути), «was replaced while it was being verified».
5. **Песочница**: пока shader worker жив,
   `python3 -c 'import ctypes;l=ctypes.CDLL(None);print(l.sandbox_check(PID,None,0))'` — `1`;
   `log stream --style compact --predicate 'sender=="Sandbox"'` во время компиляции — без
   `deny` нужных операций.
6. **Явные отказы**: тексты — в [списке выше](#7-что-в-бете-не-работает).
7. **Manager**: после `install.sh` `launchctl print "$S"` — `state = running`; в
   `engine.err.log` нет ошибки старта; `manager status` отвечает;
   `wallarium-picker` видит экраны и включает обои; выйти и войти — обои на месте;
   `launchctl kickstart -k "$S"` — перезапуск с теми же обоями, в `$TMPDIR/wallarium-store/` новый
   каталог; `kill -9` manager'а — его worker'ы гаснут сами, launchd поднимает manager снова
   (не чаще раза в 10 с); `uninstall.sh` — агент и бинари удалены, логи и назначения остались.
8. **Значок в строке меню** (необязательно): соберите `wallarium-tray` из корня репозитория
   и запустите его после установки службы.

   ```sh
   cargo build --release --locked -p wlr-gui --bin wallarium-tray
   codesign --force --sign - target/release/wallarium-tray
   target/release/wallarium-tray
   ```

   Значок появляется, меню открывается щелчком. Выберите «Выход» («Quit»): служба
   останавливается, обои исчезают, открытое окно закрывается, процесс значка завершается с
   кодом 0, без зависания.

Для разбора прав и подписи дополнительно:

```sh
codesign -dv ~/Applications/Wallarium/bin/*
ls -ld@e / /Users ~ ~/Applications ~/Applications/Wallarium ~/Applications/Wallarium/bin
log show --last 10m --predicate 'sender=="Sandbox"'
```

## Для разработчика на Mac

См. [архитектуру](../../docs/architecture.md)
(«Правила зависимостей», «Платформенная абстракция»).

| Что | Где |
|---|---|
| Окно фона, экраны, display link, главный поток | `crates/wlr-platform/src/platform_macos.rs`, `appkit.rs`, `appkit_screen.rs`, `native_appkit.rs` |
| Песочница worker'ов (Seatbelt), лимиты, выход через kqueue | `crates/wlr-process/src/seatbelt.rs`, `limits.rs`, `exit_watch.rs`, `supervisor.rs` |
| Worker'ы на стороне host: путь запуска, Mach-O | `crates/wlr-app/src/process_supervisor.rs` (`worker_exec_path`, `native_executable_magic`), `trusted_worker.rs` |
| Сами worker'ы | `crates/wlr-shader-worker/src/unix.rs`, `crates/wlr-script/src/worker.rs` |
| Правило доверия путей, бандл `.app`, install.json | `crates/wlr-host-env/src/executable.rs`, `install.rs` |
| Manager на macOS: worker'ы, сигнал, свой исполняемый, наблюдение за родителем | `process_supervisor.rs` (`exit_handle`, `signal_child`, `pinned_exec_path`, `stop_with_parent`), `control_transport.rs` (пир) в `crates/wlr-app/src/`; `crates/wlr-process/src/exit_watch.rs` (`exit_fd`) |
| Web, звук | `web_unsupported.rs`, `audio.rs` (`report_backend`, `native_output_available`) в `crates/wlr-app/src/` |
| `manager quiesce` вне Linux (прежний клиент) | `crates/wlr-app/src/manager_client.rs` |
| Значок в строке меню | `crates/wlr-gui/src/bin/wallarium-tray/macos.rs`, `menu_bar.rs` |
| Служба в GUI (launchd) | `crates/wlr-gui/src/service.rs`, `crates/wlr-gui/src/service/` |
| Видео: путь входного файла для ffmpeg | `crates/wlr-video/src/ffmpeg_input.rs` |
| Шрифты | `crates/wlr-app/src/main.rs` (`system_font_roots_for`), `crates/wlr-content/src/scene/system_font.rs` |
| Установка | этот каталог; тест `tools/tests/test_macos_install.py` |

Правила:

- **Граница ОС**: `#[cfg]` только на объявлениях модулей и в фабриках/швах адаптеров; в логике
  manager и сеансов условий по ОС нет; недоступное — явный `Unsupported` (fail closed), а не
  «нет». Trait — только при реальной подмене в рантайме.
- **Безопасность не ослаблять**: обои, шейдеры, скрипты, медиа — недоверенный ввод;
  нельзя расширять профиль Seatbelt «на всякий случай» (только конкретная операция с
  обоснованием), снимать правило владельца путей, доверять Homebrew, ловить панику вместо ошибки.
  Если правило мешает — сообщить, а не обходить.
- Не сохранять ошибку ради «чтобы заработало»: исправление — с регрессионным тестом, который
  без исправления падает.
- Ссылки на решения указывают идентификатор `<area>/<slug>` по правилам проекта.
  `docs/` обновляется в том же коммите, что и изменение поведения.

Сборка и проверки на Mac (`tools/heavy.sh` — правило хоста авторов, на Mac cargo запускается
напрямую):

```sh
cargo build -p wlr-app -p wlr-shader-worker -p wlr-script --bins   # отладочная сборка
cargo check -p wlr-app --bins
cargo test -p wlr-host-env -p wlr-process -p wlr-content           # точечно, по затронутым крейтам
cargo test -p wlr-app -- system_font                              # один тест по имени
cargo clippy -p <крейт> --all-targets -- -D warnings
cargo fmt --all --check
python3 -m unittest tools.tests.test_macos_install                             # тест установщика
```

Отладочную сборку из `target/debug` тоже можно запускать с `--shader-worker`/`--script-worker`,
если каталог репозитория и все каталоги над ним — ваши без записи для группы.
