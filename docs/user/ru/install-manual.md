# Установка вручную

[English](../install-manual.md) | Русский

Большинству хватает [одной команды](install.md#одна-команда). Эта страница — про остальные способы.

- [Архив выпуска](#архив-выпуска)
- [Arch Linux: сборка по рецепту](#arch-linux-сборка-по-рецепту)
- [Браузер в своей папке](#браузер-в-своей-папке)
- [Установка собственной сборки](#установка-собственной-сборки)
- [Удаление вручную](#удаление-вручную)

Как подключить репозиторий пакетов без скрипта, написано [на странице установки](install.md#подключение-репозитория-вручную).

## Архив выпуска

[Одна команда](install.md#одна-команда) с `--home` сама скачает, проверит и поставит архив;
ниже — то же самое вручную.

Архив работает на дистрибутивах x86-64 с **glibc 2.39 или новее**: Ubuntu 24.04 и новее, Debian 13
и новее, актуальные Fedora и Arch и основанные на них. Веб-обоям в Ubuntu нужен
[ещё один шаг](install.md#веб-обои-в-ubuntu). Свою версию покажет
`getconf GNU_LIBC_VERSION`; установщик её тоже проверяет. На Debian 12, Ubuntu 22.04 и
дистрибутивах с musl, например Alpine, архив не работает; на системах со старой glibc
[соберите программу из исходников](../../../README.ru.md#сборка-из-исходников).

Аппаратное декодирование видео использует библиотеки FFmpeg вашего дистрибутива: поддерживаются
FFmpeg 6, 7, 8 и 9, они ставятся вместе с пакетом `ffmpeg`. С другой версией FFmpeg видео тоже
показывается, но декодируется на процессоре.

Скачайте `wallarium-NEXT_VERSION-x86_64-linux.tar.zst` и лежащий рядом файл `.sha256` со
[страницы выпусков](https://github.com/wallarium/wallarium/releases/latest). Затем:

```sh
sha256sum -c wallarium-NEXT_VERSION-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-NEXT_VERSION-x86_64-linux.tar.zst
cd wallarium-NEXT_VERSION-x86_64-linux
./install.sh
```

Установщик работает в домашнем каталоге без прав root. Для установки требуется абсолютный
`XDG_RUNTIME_DIR`. Ему нужен `python3`, а для браузера — `bzip2`, `strip` (binutils)
и `curl` или `wget`. Сначала установщик проверяет их и остальные системные зависимости и перечисляет
всё, чего не хватает, а затем:

- скачивает браузер для веб-обоев, CEF 158.0.7 (около 340 МБ), проверяет его SHA-256 и
  распаковывает в `~/.local/share/wallarium/runtime/` (пропустить — `--no-cef`);
- кладёт движок и вспомогательные программы в каталог с номером версии внутри
  `~/.local/opt/wallarium/releases/`;
- ставит команду запуска службы `~/.local/bin/wallarium-session` и пользовательский юнит systemd
  `~/.config/systemd/user/wallarium.service`;
- добавляет в меню приложений **Wallarium**, в KDE Plasma — тип обоев **Wallarium**, в GNOME Shell —
  расширение Wallarium;
- записывает сведения об установке в `~/.local/share/wallarium/install.json`;
- создаёт ссылки на `wallarium`, `wallarium-picker` и `wallarium-tray` в `~/.local/bin`;
- в сеансе Wayland запускает службу, а если панель умеет его показать, то и значок в трее (`--no-start` это пропускает;
  `--niri-autostart` также добавляет трей в конфигурацию niri).

Если обои, которые стояли раньше, не могут запуститься (их папка удалена или веб-обои недоступны),
установка всё равно доводится до конца, а в конце названы монитор и причина.

`./install.sh --help` перечисляет все параметры. Убедитесь, что `~/.local/bin` есть в `PATH`,
или вызывайте команды по полному пути.

Чтобы вернуться к предыдущей версии, запустите `install.sh` из её архива. Браузер прежней версии удаляется, когда он не нужен ни одной из двух
оставленных версий.

Дальше — [Первый запуск](install.md#первый-запуск).

## Arch Linux: сборка по рецепту

Рецепты лежат здесь же, в `packaging/aur/`, — для тех, кому `makepkg` удобнее репозитория пакетов. В AUR их нет.

- **`wallarium-bin`** — готовая сборка выпуска.
- **`wallarium-git`** — собирает свежий `main` из исходников (это небыстро; нужен `cargo`).
- **`wallarium-cef158-bin`** — браузер для веб-обоев.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium/packaging/aur/wallarium-bin && makepkg -si
```

Чтобы обновить, остановите службу (`systemctl --user stop wallarium.service`), пересоберите пакет по новому рецепту и снова запустите её
(`wallarium-session start`). Если остался `wallarium-cef135-bin`, соберите `wallarium-cef158-bin` и удалите старый: `sudo pacman -R wallarium-cef135-bin`.

Если позже подключить репозиторий пакетов, его пакет заменит `wallarium-bin`. А `wallarium-git` сначала удалите сами: `sudo pacman -R wallarium-git`.

Дальше — [Первый запуск](install.md#первый-запуск).

## Браузер в своей папке

Веб-обои работают в Chromium Embedded Framework, причём нужна именно версия **CEF 158.0.7**. Обычно она приходит одним из этих путей:

- **Пакеты:** `wallarium-web` из репозитория или `wallarium-cef158` из того же [выпуска](https://github.com/wallarium/wallarium/releases), что и
  скачанный вами пакет `wallarium`.
- **Рецепт:** `wallarium-cef158-bin`.
- **Архив:** `install.sh` ставит её, если вы не передали `--no-cef`. Чтобы добавить её позже, запустите его ещё раз без этого параметра;
  `--cef-archive FILE` берёт уже скачанный архив.

Только если нужно другое место:

1. Скачайте `cef_binary_158.0.7+g8900448+chromium-158.0.8127.108_linux64_minimal.tar.bz2` с
   <https://cef-builds.spotifycdn.com/index.html> (Linux 64-bit, версия 158.0.7, «Minimal
   Distribution»).
2. Скопируйте файлы браузера в один плоский каталог, например `~/.local/opt/wallarium/cef158`:

   ```sh
   D=~/.local/opt/wallarium/cef158
   tar -xjf cef_binary_158.0.7*_linux64_minimal.tar.bz2
   cd cef_binary_158.0.7*_linux64_minimal
   mkdir -p "$D/locales"
   cp Release/libcef.so Release/libvk_swiftshader.so \
      Release/v8_context_snapshot.bin Release/vk_swiftshader_icd.json \
      Resources/icudtl.dat Resources/resources.pak \
      Resources/chrome_100_percent.pak Resources/chrome_200_percent.pak "$D/"
   cp Resources/locales/*.pak "$D/locales/"
   strip --strip-unneeded "$D/libcef.so" "$D/libvk_swiftshader.so"   # из binutils
   chmod -R go-w "$D"
   ```

   Без `strip` библиотека слишком велика, и Wallarium её не возьмёт. Копируйте настоящие файлы, а не символические ссылки, и оставьте каталог доступным для записи
   только вам: Wallarium не берёт браузер, который мог бы изменить кто-то другой.
3. Добавьте каталог в `~/.local/share/wallarium/install.json` как `"cef_runtime"` (абсолютный
   путь, например `"cef_runtime": "/home/you/.local/opt/wallarium/cef158"`) и перезапустите
   службу: `systemctl --user restart wallarium.service`.

   Если стоят пакеты, сначала скопируйте туда весь файл `/usr/share/wallarium/install.json`: Wallarium читает только один из двух. После обновления сверяйте
   свою копию с новой.

## Установка собственной сборки

После [сборки из исходников](../../../CONTRIBUTING.md#building) установите сборку как
пользовательскую службу и добавьте окно и значок в трее. Команды выполняются из каталога
репозитория; `engine-install` и `gui-install` принимают `--dry-run`, чтобы сначала показать план.

```sh
# Программы, команда запуска и пользовательский юнит systemd; запускает службу.
python3 tools/package.py engine-install --release-dir wallarium-dev \
  --from-target target/release --start

# Окно, трей, тип обоев Plasma и расширение GNOME из того же выпуска; добавьте
# --niri-autostart, чтобы трей запускался с niri.
REL=~/.local/opt/wallarium/releases/wallarium-dev
python3 tools/package.py gui-bundle --release-dir "$REL" \
  --target-dir target/release --data-dir crates/wlr-gui/data
python3 tools/package.py gui-install --release-dir "$REL"
```

Чтобы включить веб-обои, добавьте к `engine-install` `--cef-runtime /absolute/path/to/cef158`
(как устроен каталог, см. [Браузер в своей папке](#браузер-в-своей-папке)). Для более новой сборки
выберите новое имя выпуска и выполните с ним все три команды, в `--release-dir` и в `REL`. `gui-uninstall` убирает пункты меню,
тип обоев Plasma и расширение GNOME, кроме файлов, которые вы изменили.

## Удаление вручную

Сначала остановите службу: `systemctl --user stop wallarium.service`.

- **Ubuntu, Debian:** `sudo apt purge wallarium wallarium-web wallarium-cef158 wallarium-repository`
- **Fedora:** `sudo dnf remove wallarium wallarium-web wallarium-cef158 wallarium-repository`. Ключ остаётся в rpm;
  его убирает `sudo rpmkeys --delete ОТПЕЧАТОК`.
- **Arch:** `sudo pacman -Rn wallarium wallarium-repository`, а также `wallarium-web wallarium-cef158`, если они есть; пакет, собранный по рецепту, называется `wallarium-bin` или
  `wallarium-git`. Строка в `/etc/pacman.conf` уходит вместе с пакетом.
- **Архив:** `./uninstall.sh` из архива. Он удалит всё, что добавил установщик, и целиком папки типа обоев Plasma и расширения GNOME, вместе с
  вашими правками в них. `./uninstall.sh --purge` удалит также настройки и выбранные обои.

Что остаётся в домашнем каталоге, перечислено в разделе [«Удаление»](install.md#удаление). Могут остаться ещё две папки:
`$XDG_RUNTIME_DIR/wallarium`, которая исчезнет после выхода из сеанса, и `~/.local/state/wallarium-store` от прежних версий.
