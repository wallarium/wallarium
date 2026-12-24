# Установка вручную

[English](../install-manual.md) | Русский

Обычно достаточно [одной команды](install.md#одна-команда). Здесь описаны остальные способы установки.

- [Архив выпуска](#архив-выпуска)
- [Arch Linux: сборка по рецепту](#arch-linux-сборка-по-рецепту)
- [Браузер в своей папке](#браузер-в-своей-папке)
- [Установка собственной сборки](#установка-собственной-сборки)
- [Удаление вручную](#удаление-вручную)

Подключение репозитория пакетов без скрипта описано [на странице установки](install.md#подключение-репозитория-вручную).

## Архив выпуска

[Команда установки](install.md#одна-команда) с `--home` скачивает, проверяет и устанавливает архив автоматически.
Ниже — то же самое вручную.

Архив работает на дистрибутивах x86-64 с **glibc 2.39 или новее**: Ubuntu 24.04 и новее, Debian 13
и новее, актуальные Fedora и Arch и основанные на них. Веб-обоям в Ubuntu нужен
[ещё один шаг](install.md#веб-обои-в-ubuntu). Версию glibc показывает
`getconf GNU_LIBC_VERSION`; установщик её тоже проверяет. На Debian 12, Ubuntu 22.04 и
дистрибутивах с musl, например Alpine, архив не работает; на системах со старой glibc
[соберите программу из исходников](../../../README.ru.md#сборка-из-исходников).

Аппаратное декодирование видео использует библиотеки FFmpeg вашего дистрибутива: поддерживаются
FFmpeg 6, 7, 8 и 9, они ставятся вместе с пакетом `ffmpeg`. С другими версиями FFmpeg видео
декодируется на процессоре.

Скачайте `wallarium-NEXT_VERSION-x86_64-linux.tar.zst` и файл `.sha256` со
[страницы выпусков](https://github.com/wallarium/wallarium/releases/latest). Затем:

```sh
sha256sum -c wallarium-NEXT_VERSION-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-NEXT_VERSION-x86_64-linux.tar.zst
cd wallarium-NEXT_VERSION-x86_64-linux
./install.sh
```

Архив устанавливается в домашний каталог без прав root. В `XDG_RUNTIME_DIR` должен быть абсолютный путь.
Нужен `python3`, а для браузера — `bzip2`, `strip` (binutils)
и `curl` или `wget`. Установщик проверяет зависимости и показывает, чего не хватает, а затем:

- скачивает браузер для веб-обоев, CEF 158.0.7 (около 340 МБ), проверяет его SHA-256 и
  распаковывает в `~/.local/share/wallarium/runtime/` (пропустить — `--no-cef`);
- копирует программы в каталог с номером версии внутри
  `~/.local/opt/wallarium/releases/`;
- устанавливает команду запуска службы `~/.local/bin/wallarium-session` и пользовательский юнит systemd
  `~/.config/systemd/user/wallarium.service`;
- добавляет в меню приложений **Wallarium**, в KDE Plasma — тип обоев **Wallarium**, в GNOME Shell —
  расширение Wallarium;
- записывает сведения об установке в `~/.local/share/wallarium/install.json`;
- создаёт ссылки на `wallarium`, `wallarium-picker` и `wallarium-tray` в `~/.local/bin`;
- в сеансе Wayland запускает службу и значок в трее, если панель его поддерживает (`--no-start` отключает этот шаг;
  `--niri-autostart` также добавляет трей в конфигурацию niri).

Если ранее выбранные обои не запускаются (их папка удалена или веб-обои недоступны),
установка всё равно завершится, а в конце будут указаны монитор и причина.

`./install.sh --help` перечисляет все параметры. Убедитесь, что `~/.local/bin` есть в `PATH`,
или указывайте полный путь к командам.

Чтобы вернуться к предыдущей версии, запустите `install.sh` из её архива. Браузер прежней версии удаляется, когда он не нужен ни одной из двух
оставленных версий.

Дальше — [Первый запуск](install.md#первый-запуск).

## Arch Linux: сборка по рецепту

Рецепты для `makepkg` находятся в этом репозитории, в `packaging/aur/`. В AUR они не опубликованы.

- **`wallarium-bin`** — готовая сборка выпуска.
- **`wallarium-git`** — сборка текущей ветки `main` из исходников (долго; нужен `cargo`).
- **`wallarium-cef158-bin`** — браузер для веб-обоев.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium/packaging/aur/wallarium-bin && makepkg -si
```

Чтобы обновить, остановите службу (`systemctl --user stop wallarium.service`), пересоберите пакет по новому рецепту и снова запустите её
(`wallarium-session start`). Если установлен старый `wallarium-cef135-bin`, соберите `wallarium-cef158-bin` и удалите старый: `sudo pacman -R wallarium-cef135-bin`.

Если позже подключить репозиторий пакетов, его пакет заменит `wallarium-bin`. `wallarium-git` нужно сначала удалить вручную: `sudo pacman -R wallarium-git`.

Дальше — [Первый запуск](install.md#первый-запуск).

## Браузер в своей папке

Веб-обои работают в Chromium Embedded Framework. Нужна именно версия **CEF 158.0.7**. Обычно она устанавливается одним из этих способов:

- **Пакеты:** `wallarium-web` из репозитория или `wallarium-cef158` из того же [выпуска](https://github.com/wallarium/wallarium/releases), что и
  установленный пакет `wallarium`.
- **Рецепт:** `wallarium-cef158-bin`.
- **Архив:** `install.sh` устанавливает её, если не указан `--no-cef`. Чтобы добавить её позже, запустите его ещё раз без этого параметра;
  `--cef-archive FILE` использует уже скачанный архив.

Если браузер должен находиться в другом каталоге:

1. Скачайте `cef_binary_158.0.7+g8900448+chromium-158.0.8127.108_linux64_minimal.tar.bz2` с
   <https://cef-builds.spotifycdn.com/index.html> (Linux 64-bit, версия 158.0.7, «Minimal
   Distribution»).
2. Скопируйте файлы браузера в один каталог без вложенных папок, кроме `locales`, например `~/.local/opt/wallarium/cef158`:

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

   Без `strip` библиотека превышает допустимый размер 512 МиБ, и браузер не запустится. Копируйте сами файлы, а не символические ссылки. Права на запись в каталог должны быть
   только у вас, иначе Wallarium не будет использовать этот браузер.
3. Добавьте каталог в `~/.local/share/wallarium/install.json` как `"cef_runtime"` (абсолютный
   путь, например `"cef_runtime": "/home/you/.local/opt/wallarium/cef158"`) и перезапустите
   службу: `systemctl --user restart wallarium.service`.

   При установке из пакетов сначала скопируйте туда весь файл `/usr/share/wallarium/install.json`: Wallarium читает только один из двух файлов. После каждого обновления сравнивайте
   копию с новой версией.

## Установка собственной сборки

После [сборки из исходников](../../../CONTRIBUTING.md#building) установите её как
пользовательскую службу и добавьте окно и значок в трее. Команды выполняются из каталога
репозитория; `engine-install` и `gui-install` с параметром `--dry-run` только показывают план.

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
(структура каталога — в разделе [Браузер в своей папке](#браузер-в-своей-папке)). Для более новой сборки
укажите новое имя выпуска в `--release-dir` и `REL` и выполните все три команды. `gui-uninstall` удаляет пункты меню,
тип обоев Plasma и расширение GNOME, кроме файлов, которые вы изменили.

## Удаление вручную

Сначала остановите службу: `systemctl --user stop wallarium.service`.

- **Ubuntu, Debian:** `sudo apt purge wallarium wallarium-web wallarium-cef158 wallarium-repository`
- **Fedora:** `sudo dnf remove wallarium wallarium-web wallarium-cef158 wallarium-repository`. Ключ остаётся в базе rpm.
  Чтобы удалить его, выполните `sudo rpmkeys --delete ОТПЕЧАТОК`.
- **Arch:** `sudo pacman -Rn wallarium wallarium-repository`, а также `wallarium-web wallarium-cef158`, если они есть; пакет, собранный по рецепту, называется `wallarium-bin` или
  `wallarium-git`. Строка в `/etc/pacman.conf` удаляется вместе с пакетом.
- **Архив:** `./uninstall.sh` из архива. Он удаляет все установленные файлы, а также папки типа обоев Plasma и расширения GNOME вместе с
  вашими изменениями. `./uninstall.sh --purge` удаляет также настройки.

Что остаётся в домашнем каталоге, перечислено в разделе [«Удаление»](install.md#удаление). Могут остаться ещё две папки:
`$XDG_RUNTIME_DIR/wallarium`, которая удаляется после выхода из сеанса, и `~/.local/state/wallarium-store` от прежних версий.
