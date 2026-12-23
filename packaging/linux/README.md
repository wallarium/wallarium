# Linux (x86_64): установка из архива

Готовый архив релиза ставится в домашний каталог без root. Для Arch Linux есть
пакеты AUR: `wallarium-bin` (тот же архив), `wallarium-git` (сборка из исходников) и
`wallarium-cef158-bin` (браузер для Web-обоев), рецепты — в [packaging/aur](../aur).
Файлы deb и rpm собираются [из того же архива](#пакеты-deb-и-rpm).

## Установка

Скачайте с [GitHub Releases](https://github.com/wallarium/wallarium/releases) архив
`wallarium-<версия>-x86_64-linux.tar.zst` и файл `.sha256` рядом с ним:

```sh
sha256sum -c wallarium-0.1.0-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-0.1.0-x86_64-linux.tar.zst
cd wallarium-0.1.0-x86_64-linux
./install.sh
```

`install.sh` сначала проверяет зависимости и перечисляет все недостающие сразу:
glibc 2.39 или новее, python3 (сам установщик), загрузчик Vulkan `libvulkan.so.1` и драйвер, `libpulse.so.0`,
`/usr/bin/ffmpeg` и `/usr/bin/ffprobe`, `/usr/bin/bwrap` (bubblewrap), `/usr/bin/timeout`,
работающий `systemctl --user`, cgroup v2. Пробный запуск `bwrap` с новыми пространствами имён
проверяет песочницу Web-обоев; отказ — предупреждение, установка продолжается. Без Web-обоев не нужны `curl`/`wget`, `bzip2` и `strip`:
без него `libcef.so` занимает 1,5 ГБ, а движок не берёт файл среды больше 512 МиБ.
Затем он:

1. Скачивает официальный CEF 158.0.7 (Linux x64, minimal, около 340 МБ), сверяет SHA-256 и
   раскладывает нужные файлы в `~/.local/share/wallarium/runtime/cef158-158.0.7`. Уже
   установленный CEF с той же суммой не скачивается заново. Если данных нет 25 секунд, загрузка
   продолжается с того же места в новом соединении; десять таких попыток подряд без данных — отказ.
2. Копирует релиз в `~/.local/opt/wallarium/releases/<релиз>` и сверяет файлы с
   `release-info.json`.
3. Ставит движок как пользовательский сервис (`tools/package.py engine-install`):
   `~/.local/bin/wallarium-session`, `~/.config/systemd/user/wallarium.service` (не
   включается), `~/.local/share/wallarium/install.json`. Для установки нужен
   абсолютный `XDG_RUNTIME_DIR`. В сеансе Wayland сервис запускается.
4. Ставит окно выбора обоев и трей (`gui-install`): пункты меню и значки в
   `~/.local/share`, тип обоев «Wallarium» для KDE Plasma; трей запускается, если в сеансе
   есть область уведомлений.
5. Если в системе есть GNOME Shell, кладёт расширение
   `~/.local/share/gnome-shell/extensions/wallarium@wallarium.github.io` и пишет, как его
   включить; сам не включает.
6. Создаёт ссылки `~/.local/bin/{wallarium,wallarium-picker,wallarium-tray}`.

Флаги:

| Флаг | Что делает |
|---|---|
| `--no-cef` | не скачивать CEF: Web-обои недоступны |
| `--cef-archive FILE` | взять уже скачанный архив CEF (сумма всё равно сверяется) |
| `--no-start` | не запускать сервис и трей, не трогать конфиг niri |
| `--niri-autostart` | добавить запуск трея в конфиг niri |
| `--skip-checks` | не проверять зависимости |
| `--systemctl PATH` | другой бинарь systemctl |
| `-h`, `--help` | справка |

Автозапуск сервиса при входе — по выбору пользователя: в niri строка
`spawn-at-startup "wallarium-session" "start"`, в других Wayland-сеансах —
`wallarium-session start` из автозапуска сеанса, в X11 (Cinnamon, XFCE, MATE) —
`wallarium-session session`.

Рабочее состояние сервиса хранится на tmpfs в `$XDG_RUNTIME_DIR/wallarium/store`.
При перезапуске сервиса оно сохраняется. После удаления runtime-каталога при выходе
из последнего сеанса или при перезагрузке сбрасываются ревизия, история запусков,
сбои и временный режим `desktop-policy`. Назначения, настройки и список включённых
мониторов восстанавливаются из `~/.local/state/wallarium/intent.json`.

## Обновление и удаление

Обновление — `./install.sh` из нового архива: сервис останавливается, переключается на
новый релиз и запускается снова, если работал. После остановки установщик удаляет
прежний дисковый Store `~/.local/state/wallarium-store`, если это обычный каталог
пользователя. Хранятся текущий релиз и последний, чья установка до него дошла до конца
(`release` в `~/.local/share/wallarium/gui-install.json`); остальные удаляются. Без этой записи и при
повторной установке того же релиза ничего не удаляется. Браузерная среда удаляется, когда она не нужна ни
одному из оставшихся релизов: нужную версию называет `cef` в `release-info.json`, у релизов до 0.1.0 это 135.0.17.
С `--no-cef` запись о среде в `install.json` не меняется; среду другой сборки manager не допускает
(`wrong-version`).
Если новая служба работает, а сохранённые обои не запустились, это предупреждение с монитором и причиной:
установка завершается с кодом 0.
Сохранённое состояние другой версии откладывается как `*.old-v<N>`, обои выбираются заново.

`./uninstall.sh` останавливает сервис и трей и удаляет релизы, launcher, unit, пункты меню,
значки, CEF и рабочий Store в runtime-каталоге. Настройки и выбранные обои
(`~/.config/wallarium`, `~/.local/state/wallarium`) остаются.
`--purge` удаляет их, кэш и оставшийся прежний дисковый Store.

## Сборка архива

Одна команда из репозитория; на машине нужны `podman`, `python3`, `zstd` и `strip`:

```sh
tools/heavy.sh --exclusive packaging/linux/build-archive.sh
tools/package.py aur-bin-update --archive dist-out/wallarium-0.1.0-x86_64-linux.tar.zst
```

`build-archive.sh` собирает бинари в контейнере Ubuntu 24.04 (`build/Containerfile`). Закреплено всё, от
чего зависит результат компиляции: образ, снимок пакетов, Rust и заголовки FFmpeg; поэтому один и тот же
коммит даёт одинаковые файлы в `target/portable/release`. Вне снимка ставится только
`ca-certificates` для загрузок. Архив упаковывают `strip` и `zstd` самой машины, поэтому на
машинах с другими их версиями он может отличаться. Checkout
смонтирован в `/src`, и пути сборочной машины в бинари не попадают. Сборка лежит в
`target/portable`, архив — в `dist-out/`; остальные аргументы передаются `release-archive`.

Два обещания архива заданы константами `tools/package_release.py` и проверяются в каждом бинаре:

- `GLIBC_FLOOR` — самая старая glibc, с которой архив запускается (2.39, как в образе). Бинарь,
  который требует более новую версию символа, отклоняется; `install.sh` сверяет с ней систему.
- `AVCODEC_MAJORS` — старшие версии libavcodec, с которыми работает `wlr-video-hwdec`. Он загружает
  системный FFmpeg при запуске и содержит по копии шима на каждую версию. Новая старшая версия
  FFmpeg добавляется строкой в `Containerfile` и в эту константу.

`release-archive` берёт семь бинарей (`strip --strip-debug`), шаблоны systemd, данные GUI,
уведомления о лицензиях, тексты лицензий крейтов и стандартной библиотеки Rust (их пишет рядом с бинарями
`tools/crate_licenses.py`), `LICENSE`, `THIRD-PARTY-NOTICES.md`, `install.sh` и
`uninstall.sh`. Бинарь с путём checkout, target или `$HOME` отклоняется. Архив
детерминирован при заданном `SOURCE_DATE_EPOCH` (иначе — время коммита HEAD).
`aur-bin-update` записывает версию и SHA-256 архива в `packaging/aur/wallarium-bin`.

## Пакеты deb и rpm

Собираются из готового архива (рядом лежит его `.sha256`), код второй раз не компилируется; для второй
команды нужен только `podman`. Архив должен быть собран `build-archive.sh`: выпуски до
0.1.0 собраны на Arch, и из них пакеты не получаются.

```sh
tools/heavy.sh --exclusive packaging/linux/build-archive.sh
tools/heavy.sh packaging/linux/build-packages.sh --archive dist-out/wallarium-0.1.0-x86_64-linux.tar.zst
```

Порядок релиза: архив, затем оба пакета с CEF (без `--no-cef`), и только потом публикация архива.
Сборка пакета CEF — единственное место, где build ID из `crates/wlr-app/src/manager_cef_runtime.rs`
сверяется с настоящей `libcef.so`. Если после смены версии CEF его забыли обновить, архив всё равно
собирается, но manager отвергает правильную среду (`wrong-version`), и Web-обои недоступны у всех.

Рядом с архивом появляются `wallarium` и `wallarium-cef158` в `.deb` и `.rpm`, у каждого — `.sha256`; их
можно приложить к релизу. `--release N` — новая упаковка той же версии, `--no-cef` — без браузерной
среды, `--cef-archive FILE` — уже скачанный архив CEF, `--out-dir DIR` — другой каталог. Один и тот же
архив даёт одинаковые файлы.

Раскладка в `/usr` и подстановки в launcher и unit описаны один раз — в рецептах `packaging/aur`:
`packages/stage.sh` выполняет их `prepare()` и `package()`. Остальное в `packages/` — то, чем форматы
различаются:

- зависимости от библиотек находят `dpkg-shlibdeps` и `rpm`; загружаемое при работе и запускаемые
  программы перечислены в `*.control` и `*.spec`;
- `wallarium.apparmor` ставит только deb: Ubuntu запрещает пространства имён пользователей, и профиль
  даёт их тому `bwrap`, который запускает движок, а профиль самой системы не трогает;
- служба не включается и не перезапускается: обновлять пакет нужно при остановленной службе.
