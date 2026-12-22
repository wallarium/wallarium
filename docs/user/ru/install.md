# Установка Wallarium

[English](../install.md) | Русский

Здесь описано, как установить Wallarium и необязательную среду для веб-обоев, как запускать его
вместе с сеансом и как удалить. Что нужно заранее, см. в разделе
[Требования](../../../README.ru.md#требования).

- [Перед началом](#перед-началом)
- [Arch Linux (AUR)](#arch-linux-aur)
- [Пакеты для Ubuntu, Debian и Fedora](#пакеты-для-ubuntu-debian-и-fedora)
- [Архив релиза (Ubuntu, Debian, Fedora, Arch)](#архив-релиза-ubuntu-debian-fedora-arch)
- [Веб-обои: среда CEF](#веб-обои-среда-cef)
- [Первый запуск](#первый-запуск)
- [Запуск вместе с сеансом](#запуск-вместе-с-сеансом)
- [Обновление](#обновление)
- [Удаление](#удаление)
- [Установка собственной сборки](#установка-собственной-сборки)

## Перед началом

1. **Wallpaper Engine в Steam.** Установите Wallpaper Engine (приложение 431960) в Steam. Это
   приложение для Windows, но запускать его не придётся: Wallarium нужны только файлы, которые
   скачивает Steam. Если Steam не предлагает установку, включите Steam Play для всех остальных
   продуктов в разделе настроек Steam «Совместимость». Главное — чтобы появился каталог
   `steamapps/common/wallpaper_engine`.
2. **Подпишитесь на обои** в [Мастерской Steam](https://steamcommunity.com/app/431960/workshop/).
   Steam скачивает их в `steamapps/workshop/content/431960`. Wallarium сам находит обычную
   установку Steam, установки из Flatpak и Snap и все каталоги библиотеки Steam.
3. **Системные пакеты.** Движку нужны драйвер Vulkan, FFmpeg, bubblewrap и клиентская библиотека
   PulseAudio (сервер PulseAudio из PipeWire тоже подходит). Например:

   | Дистрибутив | Пакеты |
   |---|---|
   | Arch, CachyOS, EndeavourOS, Manjaro | `vulkan-icd-loader`, драйвер Vulkan (`vulkan-intel`, `vulkan-radeon` или `nvidia-utils`), `ffmpeg`, `bubblewrap`, `libpulse` (пакет из AUR подтягивает их сам) |
   | Debian, Ubuntu | `libvulkan1`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg`, `bubblewrap`, `libpulse0` |
   | Fedora | `vulkan-loader`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg-free` с `openh264` для H.264 или `ffmpeg` из RPM Fusion ещё и для HEVC, `bubblewrap`, `pulseaudio-libs` |

   Wallarium ищет `ffmpeg`, `ffprobe` и `bwrap` только в системных каталогах (`/usr/bin` и
   подобных), и владельцем файлов должен быть root. Копия в домашнем каталоге не используется.

## Arch Linux (AUR)

В AUR пакеты пока не опубликованы. Их рецепты лежат в этом репозитории в `packaging/aur/`, и
`makepkg` собирает их так же:

- **`wallarium-bin`** — готовая сборка выпуска.
- **`wallarium-git`** — собирает свежий `main` из исходников (это небыстро; нужен `cargo`).
- **`wallarium-cef135-bin`** — среда CEF для веб-обоев.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium/packaging/aur/wallarium-bin && makepkg -si
```

Пакет ставит всё в `/usr`: движок и вспомогательные программы — в `/usr/lib/wallarium`, команды
`wallarium`, `wallarium-picker`, `wallarium-tray` и `wallarium-session` — в `/usr/bin`,
пользовательский юнит systemd `wallarium.service` (не включён) и пункты меню для окна выбора и
трея. Среда CEF для веб-обоев — отдельный пакет, pacman показывает его как необязательную
зависимость; установите его, если нужны веб-обои.

Дальше — [Первый запуск](#первый-запуск).

## Пакеты для Ubuntu, Debian и Fedora

> У версии 0.0.4 файлов deb и rpm нет, они появятся со следующим выпуском. Из опубликованного архива
> 0.0.4 их тоже не собрать: его программы запускаются только на Arch. Если пакеты нужны сейчас, сначала
> соберите архив из исходников, а затем пакеты из него:
> [обе команды](../../../packaging/linux/README.md#пакеты-deb-и-rpm).

На [странице выпусков](https://github.com/wallarium/wallarium/releases/latest) для каждого семейства
лежат два пакета, только для x86-64:

- `wallarium` — движок, окно выбора и трей;
- `wallarium-cef135` — браузерная среда, нужна только веб-обоям (скачать около 95 МБ).

Файлы deb — для Ubuntu 24.04, Ubuntu 26.04 и Debian 13, файлы rpm — для Fedora 44. Положите нужные
файлы в пустой каталог и установите их оттуда; FFmpeg, загрузчик Vulkan и остальные
зависимости добавит менеджер пакетов:

```sh
sudo apt install ./wallarium*.deb     # Ubuntu, Debian
sudo dnf install ./wallarium*.rpm     # Fedora
```

Файлы ставятся в `/usr`, как [описано для Arch](#arch-linux-aur); при установке ничего
не запускается. Позже само запускается одно: при следующем входе в Cinnamon, MATE или XFCE на X11
службу запускает `/etc/xdg/autostart/wallarium.desktop`. В других сеансах запуск
[настраиваете вы](#запуск-вместе-с-сеансом).

Пакеты берутся со страницы выпусков, а не из репозитория, поэтому сама система их не
обновляет.

- **Если раньше вы ставили архив,** сначала запустите его `./uninstall.sh`. Копия в домашнем
  каталоге важнее пакета.
- **Ubuntu и веб-обои:** пакет deb приносит профиль AppArmor `/etc/apparmor.d/wallarium`, который
  разрешает движку запускать песочницу браузера. Шаг, [описанный ниже](#веб-обои-в-ubuntu), не нужен,
  а собственные правила Ubuntu для bubblewrap остаются как есть.
- **Fedora:** пакет ставит `ffmpeg-free`: он показывает H.264 через пакет Fedora `openh264`, но не HEVC.
  Для HEVC замените его полным FFmpeg из RPM Fusion:

  ```sh
  sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
  sudo dnf swap ffmpeg-free ffmpeg --allowerasing
  ```

Дальше — [Первый запуск](#первый-запуск).

## Архив релиза (Ubuntu, Debian, Fedora, Arch)

Архив работает на дистрибутивах x86-64 с **glibc 2.39 или новее**: Ubuntu 24.04 и новее, Debian 13
и новее, актуальные Fedora и Arch и основанные на них. Веб-обоям в Ubuntu нужен
[ещё один шаг](#веб-обои-в-ubuntu). Свою версию покажет
`getconf GNU_LIBC_VERSION`; установщик её тоже проверяет. На Debian 12, Ubuntu 22.04 и
дистрибутивах с musl, например Alpine, архив не работает; на системах со старой glibc
[соберите программу из исходников](../../../README.ru.md#сборка-из-исходников).

> **Версия 0.0.4 — исключение.** Её архив собран на Arch и требует glibc 2.44, поэтому на Ubuntu,
> Debian и Fedora он не запускается. Требование выше относится к следующим выпускам. До них
> на этих дистрибутивах собирайте программу из исходников.

Аппаратное декодирование видео использует библиотеки FFmpeg вашего дистрибутива: поддерживаются
FFmpeg 6, 7, 8 и 9, они ставятся вместе с пакетом `ffmpeg`. С другой версией FFmpeg видео тоже
показывается, но декодируется на процессоре.

Скачайте `wallarium-0.0.4-x86_64-linux.tar.zst` и лежащий рядом файл `.sha256` со
[страницы выпусков](https://github.com/wallarium/wallarium/releases/latest). Затем:

```sh
sha256sum -c wallarium-0.0.4-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-0.0.4-x86_64-linux.tar.zst
cd wallarium-0.0.4-x86_64-linux
./install.sh
```

Установщик работает в домашнем каталоге без прав root. Для установки требуется абсолютный
`XDG_RUNTIME_DIR`. Сначала установщик проверяет системные зависимости и перечисляет всё,
чего не хватает, а затем:

- скачивает браузерную среду CEF 135.0.17 для веб-обоев (около 370 МБ), проверяет её SHA-256 и
  распаковывает в `~/.local/share/wallarium/runtime/` (пропустить — `--no-cef`);
- кладёт движок и вспомогательные программы в каталог с номером версии внутри
  `~/.local/opt/wallarium/releases/`;
- ставит запускатель службы `~/.local/bin/wallarium-session` и пользовательский юнит systemd
  `~/.config/systemd/user/wallarium.service`;
- добавляет в меню приложений **Wallarium** (окно выбора) и **Wallarium (значок в трее)**;
- записывает сведения об установке в `~/.local/share/wallarium/install.json`;
- создаёт ссылки на `wallarium`, `wallarium-picker` и `wallarium-tray` в `~/.local/bin`;
- в сеансе Wayland запускает службу и трей (`--no-start` это пропускает;
  `--niri-autostart` также добавляет трей в конфигурацию niri).

`./install.sh --help` перечисляет все параметры. Убедитесь, что `~/.local/bin` есть в `PATH`,
или вызывайте запускатель по полному пути.

## Веб-обои: среда CEF

Сцены и видео работают и без неё. Веб-обои работают в Chromium Embedded Framework, причём нужна
именно версия **CEF 135.0.17** (системный пакет `cef` вашего дистрибутива — другой версии и не
подойдёт). Если среды нет, окно выбора помечает веб-обои как недоступные и объясняет почему.

- **AUR:** установите необязательный пакет со средой CEF, который pacman предлагает для
  `wallarium-bin` или `wallarium-git`.
- **deb и rpm:** установите пакет `wallarium-cef135`.
- **Архив релиза:** `install.sh` ставит её, если вы не передали `--no-cef`; чтобы добавить её
  позже, запустите его ещё раз без этого флага (`--cef-archive FILE` берёт уже скачанный архив).
  Вручную её стоит ставить, только если нужно своё расположение:

  1. Скачайте `cef_binary_135.0.17+gcbc1c5b+chromium-135.0.7049.52_linux64_minimal.tar.bz2` с
     <https://cef-builds.spotifycdn.com/index.html> (Linux 64-bit, версия 135.0.17, «Minimal
     Distribution»).
  2. Скопируйте файлы среды в один плоский каталог, например `~/.local/opt/wallarium/cef135`:

     ```sh
     D=~/.local/opt/wallarium/cef135
     tar -xjf cef_binary_135.0.17*_linux64_minimal.tar.bz2
     cd cef_binary_135.0.17*_linux64_minimal
     mkdir -p "$D/locales"
     cp Release/libcef.so Release/libEGL.so Release/libGLESv2.so Release/libvk_swiftshader.so \
        Release/v8_context_snapshot.bin Release/vk_swiftshader_icd.json \
        Resources/icudtl.dat Resources/resources.pak \
        Resources/chrome_100_percent.pak Resources/chrome_200_percent.pak "$D/"
     cp Resources/locales/*.pak "$D/locales/"
     chmod -R go-w "$D"
     ```

     Копируйте настоящие файлы, а не символические ссылки, и оставьте каталог доступным для записи
     только вам: Wallarium отказывается от среды, которую мог бы изменить кто-то другой.
  3. Добавьте каталог в `~/.local/share/wallarium/install.json` как `"cef_runtime"` (абсолютный
     путь, например `"cef_runtime": "/home/you/.local/opt/wallarium/cef135"`) и перезапустите
     службу: `systemctl --user restart wallarium.service`.

Веб-обоям также нужен дистрибутив с объединённым `/usr` (`/bin`, `/lib` и `/sbin` — ссылки
внутрь `/usr`). Так устроены почти все современные дистрибутивы; в остальных сообщение об ошибке
называет мешающие записи.

### Веб-обои в Ubuntu

Этот шаг — для архива релиза; с пакетом deb ничего делать вручную не нужно.

В Ubuntu 24.04 и 26.04 веб-обои не запускаются, пока вы не добавите профиль AppArmor; сцен и видео
это не касается. Ubuntu запрещает обычным программам пространства имён пользователей, а
песочница веб-обоев (bubblewrap и Chromium внутри него) построена на них. Собственного профиля
Ubuntu `bwrap-userns-restrict`, включённого в 26.04, недостаточно: bubblewrap с ним запускается, а
Chromium внутри — нет. `install.sh` пробует песочницу и предупреждает, если в ней отказано.

Этот профиль разрешает пространства имён для bubblewrap и того, что он запускает:

```sh
sudo tee /etc/apparmor.d/wallarium-bwrap >/dev/null <<'EOF'
abi <abi/4.0>,
include <tunables/global>

profile wallarium-bwrap /usr/bin/bwrap flags=(unconfined) {
  userns,
}
EOF
if [ -e /etc/apparmor.d/bwrap-userns-restrict ]; then   # Ubuntu 26.04
  sudo ln -sf /etc/apparmor.d/bwrap-userns-restrict /etc/apparmor.d/disable/
  sudo apparmor_parser -R /etc/apparmor.d/bwrap-userns-restrict
fi
sudo apparmor_parser -r /etc/apparmor.d/wallarium-bwrap
```

Цена: любая программа любого пользователя этой машины сможет получить пространства имён через `bwrap`,
а Ubuntu ограничивает их, чтобы труднее было использовать ошибки ядра. На 26.04 это ещё и отключает
штатный профиль Ubuntu для всего, что запущено через `bwrap`. Чтобы вернуть всё назад, выполните
`sudo apparmor_parser -R /etc/apparmor.d/wallarium-bwrap`, удалите этот файл и ссылку в
`/etc/apparmor.d/disable/` и перезагрузитесь.

## Первый запуск

1. Запустите службу:

   ```sh
   wallarium-session start
   ```

   Команда передаёт переменные дисплея вашего сеанса пользовательскому менеджеру systemd и
   запускает `wallarium.service`. Проверить состояние: `systemctl --user status wallarium.service`.
2. Откройте **Wallarium** из меню приложений или запустите `wallarium-picker`.
3. Мастер настройки проведёт через четыре шага: библиотека (найденные каталоги Steam и ваши
   собственные каталоги), общие ресурсы Wallpaper Engine (находятся автоматически в
   `steamapps/common/wallpaper_engine/assets`; они нужны многим сценам), монитор и первые обои —
   из тех, что движок называет полностью поддерживаемыми.
4. По желанию запустите значок в трее: `wallarium-tray`.

Окно выбора работает и без службы: каталог можно смотреть, но чтобы применить обои, нужна служба.

## Запуск вместе с сеансом

При установке юнит не включается: служба обоев должна стартовать после композитора, внутри
графического сеанса. Попросите композитор выполнять `wallarium-session start` при входе. Тогда
служба вернёт обои, которые стояли до этого.

**niri** (`~/.config/niri/config.kdl`):

```kdl
spawn-at-startup "wallarium-session" "start"
spawn-at-startup "wallarium-tray" "--wait-for-host" "30"
```

По желанию можно оставить обои видимыми на фоне обзора (overview) правилом для слоя. Привяжите
шаблон к началу и концу строки, как показано: для ввода мыши Wallarium использует вторую, невидимую
поверхность `wallarium-input`, и непривязанное правило задело бы и её.

```kdl
layer-rule {
    match namespace="^wallarium$"
    place-within-backdrop true
}
```

**Hyprland** (`~/.config/hypr/hyprland.conf`). Первая часть строки открывает службе доступ к IPC
Hyprland, через который она встаёт на паузу под полноэкранными окнами:

```ini
exec-once = systemctl --user import-environment HYPRLAND_INSTANCE_SIGNATURE && wallarium-session start
exec-once = wallarium-tray --wait-for-host 30
```

**Sway** (`~/.config/sway/config`):

```
exec systemctl --user import-environment SWAYSOCK && wallarium-session start
exec wallarium-tray --wait-for-host 30
```

**KDE Plasma:** «Параметры системы» → «Автозапуск» → «Добавить» → «Добавить сценарий входа» и
выберите небольшой скрипт, который выполняет `wallarium-session start`. Если нужен значок, добавьте
в автозапуск приложение **Wallarium (значок в трее)**.

**Cinnamon, MATE, XFCE (X11, экспериментально):** пакеты AUR, deb и rpm ставят для этих рабочих столов
элемент автозапуска. С архивом релиза создайте `~/.config/autostart/wallarium.desktop` сами,
с абсолютным путём к запускателю (замените `/home/you`):

```ini
[Desktop Entry]
Type=Application
Name=Wallarium session
Exec=/home/you/.local/bin/wallarium-session session
OnlyShowIn=X-Cinnamon;XFCE;MATE;
NoDisplay=true
```

Действие `session` запускает службу с дисплеем этого сеанса и останавливает её при выходе из
системы.

`--wait-for-host 30` позволяет трею подождать появления панели до 30 секунд. Если панели, которая
показывает значки в трее, нет, трей завершается с кодом 3 и сообщением; так и задумано, а окно
выбора по-прежнему доступно из меню приложений.

## Обновление

- **AUR:** обновляйте как обычно (пересоберите пакет из нового рецепта: `makepkg -si`).
- **deb и rpm:** остановите службу (`systemctl --user stop wallarium.service`), установите новые файлы
  той же командой, что и в первый раз, и снова запустите службу: `wallarium-session start`.
- **Архив релиза:** скачайте новый архив и запустите его `install.sh`. Он остановит работающую
  службу, переключится на новую версию, оставит предыдущую рядом и снова запустит службу, если
  она работала.

Миграций между версиями нет: если формат сохранённого состояния изменился, старый файл
откладывается как `<name>.old-v<N>`, служба стартует с чистого листа, и обои нужно выбрать заново.
Библиотеку Steam Wallarium никогда не трогает.

## Удаление

1. Остановите службу: `systemctl --user stop wallarium.service` — и уберите добавленные строки
   автозапуска.
2. **AUR:** `sudo pacman -R wallarium-bin` (или `wallarium-git`).
   **deb:** `sudo apt purge wallarium wallarium-cef135`.
   **rpm:** `sudo dnf remove wallarium wallarium-cef135`.
   **Архив релиза:** запустите `./uninstall.sh` из архива. Он остановит службу и удалит выпуски,
   запускатель, юнит, runtime-хранилище, пункты меню, значки и среду CEF. Ваши настройки
   и сохранённые обои останутся. `./uninstall.sh --purge` удалит и их.
3. Только для пакетов: по желанию удалите настройки и сохранённое состояние: `~/.config/wallarium`,
   `~/.cache/wallarium`, `~/.local/share/wallarium` и `~/.local/state/wallarium`.
   После остановки службы можно также удалить её runtime-хранилище
   `$XDG_RUNTIME_DIR/wallarium/store` и хранилище прежних версий `~/.local/state/wallarium-store`,
   которое больше не используется.

## Установка собственной сборки

После [сборки из исходников](../../../README.ru.md#сборка-из-исходников) установите сборку как
пользовательскую службу и добавьте окно выбора и трей. Команды выполняются из каталога
репозитория; каждая принимает `--dry-run`, чтобы сначала показать план.

```sh
# Движок, вспомогательные программы, запускатель и пользовательский юнит systemd; запускает службу.
python3 tools/package.py engine-install --release-dir wallarium-dev \
  --from-target target/release --start

# Окно выбора и трей из того же выпуска; добавьте --niri-autostart, чтобы трей запускался с niri.
REL=~/.local/opt/wallarium/releases/wallarium-dev
python3 tools/package.py gui-bundle --release-dir "$REL" \
  --target-dir target/release --data-dir crates/wlr-gui/data
python3 tools/package.py gui-install --release-dir "$REL"
```

Чтобы включить веб-обои, добавьте к `engine-install` `--cef-runtime /absolute/path/to/cef135`
(как устроен каталог, см. [Среда CEF](#веб-обои-среда-cef)). Для более новой сборки снова
запустите `engine-install` с новым именем `--release-dir`; `gui-uninstall` убирает пункты меню.
