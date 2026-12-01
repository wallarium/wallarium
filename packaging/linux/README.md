# Linux (x86_64): установка из архива

Готовый архив релиза ставится в домашний каталог без root. Для Arch Linux есть
пакеты AUR: `wallarium-bin` (тот же архив), `wallarium-git` (сборка из исходников) и
`wallarium-cef135-bin` (браузер для Web-обоев), рецепты — в [packaging/aur](../aur).

## Установка

Скачайте с [GitHub Releases](https://github.com/wallarium/wallarium/releases) архив
`wallarium-<версия>-x86_64-linux.tar.zst` и файл `.sha256` рядом с ним:

```sh
sha256sum -c wallarium-0.0.1-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-0.0.1-x86_64-linux.tar.zst
cd wallarium-0.0.1-x86_64-linux
./install.sh
```

`install.sh` сначала проверяет зависимости и перечисляет все недостающие сразу:
python3 (сам установщик), загрузчик Vulkan `libvulkan.so.1` и драйвер, `libpulse.so.0`,
`/usr/bin/ffmpeg` и `/usr/bin/ffprobe`, `/usr/bin/bwrap` (bubblewrap), `/usr/bin/timeout`,
работающий `systemctl --user`, cgroup v2. Без Web-обоев не нужны `curl`/`wget` и `bzip2`.
Затем он:

1. Скачивает официальный CEF 135.0.17 (Linux x64, minimal, около 370 МБ), сверяет SHA-256 и
   раскладывает нужные файлы в `~/.local/share/wallarium/runtime/cef135-135.0.17`. Уже
   установленный CEF с той же суммой не скачивается заново.
2. Копирует релиз в `~/.local/opt/wallarium/releases/<релиз>` и сверяет файлы с
   `release-info.json`.
3. Ставит движок как пользовательский сервис (`tools/package.py engine-install`):
   `~/.local/bin/wallarium-session`, `~/.config/systemd/user/wallarium.service` (не
   включается), `~/.local/share/wallarium/install.json`. Для установки нужен
   абсолютный `XDG_RUNTIME_DIR`. В сеансе Wayland сервис запускается.
4. Ставит окно выбора обоев и трей (`gui-install`): пункты меню и значки в
   `~/.local/share`; трей запускается, если в сеансе есть область уведомлений.
5. Создаёт ссылки `~/.local/bin/{wallarium,wallarium-picker,wallarium-tray}`.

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
пользователя. Хранятся текущий и предыдущий релизы.
Сохранённое состояние другой версии откладывается как `*.old-v<N>`, обои выбираются заново.

`./uninstall.sh` останавливает сервис и удаляет релизы, launcher, unit, пункты меню,
значки, CEF и рабочий Store в runtime-каталоге. Настройки и выбранные обои
(`~/.config/wallarium`, `~/.local/state/wallarium`) остаются.
`--purge` удаляет их, кэш и оставшийся прежний дисковый Store.

## Сборка архива

Пути сборочной машины не должны попасть в бинари, поэтому release собирается с
переназначением путей: checkout, `~/.cargo` и исходники стандартной библиотеки из rustup
(их пути попадают в места паник обобщённого кода std). `RUSTFLAGS` заменяет
`.cargo/config.toml`, поэтому frame pointers указываются явно:

```sh
sysroot=$(rustc --print sysroot); commit=$(rustc -vV | sed -n 's/^commit-hash: //p')
export RUSTFLAGS="-C force-frame-pointers=yes --remap-path-prefix=$HOME/.cargo=/cargo --remap-path-prefix=$PWD=/wallarium --remap-path-prefix=$sysroot/lib/rustlib/src/rust=/rustc/$commit"
export CFLAGS="-ffile-prefix-map=$HOME/.cargo=/cargo -ffile-prefix-map=$PWD=/wallarium" CXXFLAGS="$CFLAGS"
cargo build --release --locked --workspace --bins
tools/package.py release-archive --target-dir target/release --out-dir dist-out
tools/package.py aur-bin-update --archive dist-out/wallarium-0.0.1-x86_64-linux.tar.zst
```

`release-archive` берёт шесть бинарей (`strip --strip-debug`), шаблоны systemd, данные GUI,
уведомления о лицензиях, `LICENSE`, `THIRD-PARTY-NOTICES.md`, `install.sh` и
`uninstall.sh`. Бинарь с путём checkout, target или `$HOME` отклоняется. Архив
детерминирован при заданном `SOURCE_DATE_EPOCH` (иначе — время коммита HEAD).
`aur-bin-update` записывает версию и SHA-256 архива в `packaging/aur/wallarium-bin`.
