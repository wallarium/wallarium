# Установка Wallarium

[English](../install.md) | Русский

Здесь описано, как установить Wallarium и необязательную среду для веб-обоев, как запускать его
вместе с сеансом и как удалить. Что нужно заранее, см. в разделе
[Требования](../../../README.ru.md#требования).

- [Одна команда](#одна-команда)
- [Перед началом](#перед-началом)
- [Подключение репозитория вручную](#подключение-репозитория-вручную)
- [Что делают пакеты](#что-делают-пакеты)
- [Arch Linux: сборка по рецепту](#arch-linux-сборка-по-рецепту)
- [Архив релиза (Ubuntu, Debian, Fedora, Arch)](#архив-релиза-ubuntu-debian-fedora-arch)
- [Веб-обои: среда CEF](#веб-обои-среда-cef)
- [Первый запуск](#первый-запуск)
- [Запуск вместе с сеансом](#запуск-вместе-с-сеансом)
- [Обновление](#обновление)
- [Удаление](#удаление)
- [Установка собственной сборки](#установка-собственной-сборки)

## Одна команда

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

Если нет `curl`: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`. Запускайте от своего имени,
без `sudo`: права root скрипт попросит сам, когда они понадобятся. Чтобы сначала его прочитать, скачайте,
посмотрите и запустите `sh install.sh`.

| Система (x86-64) | Что делает команда | Обновления |
|---|---|---|
| Ubuntu 24.04 и новее, Debian 13 и новее, Fedora 44, Arch и системы на их основе | подключает подписанный репозиторий Wallarium и ставит пакеты | вместе с обновлениями системы |
| другие дистрибутивы с glibc 2.39 или новее; системы, где `/usr` только для чтения, например Fedora Silverblue и SteamOS; пользователи без прав root | скачивает [архив релиза](#архив-релиза-ubuntu-debian-fedora-arch), сверяет SHA-256 и ставит в домашний каталог | та же команда ещё раз |

Скрипт показывает свои шаги и спрашивает, прежде чем что-то менять; затем ещё раз спросят сами pacman и
dnf. Повторный запуск безопасен: он обновляет Wallarium и сохраняет ваш выбор. Без терминала (в вашем
собственном скрипте) он не спрашивает и берёт значения по умолчанию. В Arch установка идёт через
`pacman -Syu`, то есть обновляется и остальная система: частичных обновлений Arch не поддерживает.

**Веб-обоям** нужна браузерная среда: ещё 120 МБ загрузки пакетом или 340 МБ с архивом. Скрипт спросит о ней;
по умолчанию — да.

Параметры пишутся после `sh -s --`, например
`curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --no-web`:

| Параметр | Значение |
|---|---|
| `--web`, `--no-web` | с веб-обоями или без них, вместо вопроса; так же их можно добавить или убрать позже |
| `--home` | архив в домашний каталог, даже если есть пакеты |
| `--remove` | удалить Wallarium и его репозиторий; настройки и выбранные обои останутся |
| `--yes` | ничего не спрашивать |
| `--dry-run` | только показать шаги |

**Если раньше вы ставили архив,** команда заменит его пакетами: поставит их, удалит копию из домашнего
каталога и сохранит настройки и выбранные обои. С `--home` она вместо этого обновит копию. Пакеты,
поставленные вручную со страницы выпусков, просто обновятся.

Дальше — [Первый запуск](#первый-запуск).

## Перед началом

1. **Wallpaper Engine в Steam.** Установите Wallpaper Engine (приложение 431960) в Steam. Это
   приложение для Windows, но запускать его не придётся: Wallarium нужны только файлы, которые
   скачивает Steam. Если Steam не предлагает установку, включите Steam Play для всех остальных
   продуктов в разделе настроек Steam «Совместимость». Главное — чтобы появился каталог
   `steamapps/common/wallpaper_engine`.
2. **Подпишитесь на обои** в [Мастерской Steam](https://steamcommunity.com/app/431960/workshop/).
   Steam скачивает их в `steamapps/workshop/content/431960`. Wallarium сам находит обычную
   установку Steam, установки из Flatpak и Snap и все каталоги библиотеки Steam.
3. **Системные пакеты** — только для архива релиза: пакеты приносят своё сами, кроме драйвера видеокарты
   NVIDIA. Движку нужны драйвер Vulkan, FFmpeg, bubblewrap и клиентская библиотека
   PulseAudio (сервер PulseAudio из PipeWire тоже подходит). Например:

   | Дистрибутив | Пакеты |
   |---|---|
   | Arch, CachyOS, EndeavourOS, Manjaro | `vulkan-icd-loader`, драйвер Vulkan (`vulkan-intel`, `vulkan-radeon` или `nvidia-utils`), `ffmpeg`, `bubblewrap`, `libpulse` |
   | Debian, Ubuntu | `libvulkan1`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg`, `bubblewrap`, `libpulse0`, `bzip2`, `binutils` |
   | Fedora | `vulkan-loader`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg-free` с `openh264` для H.264 или `ffmpeg` из RPM Fusion ещё и для HEVC, `bubblewrap`, `pulseaudio-libs`, `bzip2`, `binutils` |

   Wallarium ищет `ffmpeg`, `ffprobe` и `bwrap` только в системных каталогах (`/usr/bin` и
   подобных), и владельцем файлов должен быть root. Копия в домашнем каталоге не используется.

## Подключение репозитория вручную

То же самое делает команда. Пакет `wallarium-repository` добавляет адрес репозитория и ключ, которым тот
подписан; если что-то из этого изменится, оно придёт обновлением этого пакета.

**Ubuntu, Debian:**

```sh
wget https://wallarium.github.io/wallarium/wallarium-repository.deb
sudo apt install ./wallarium-repository.deb
sudo apt update && sudo apt install wallarium wallarium-web
```

**Fedora:**

```sh
sudo dnf install https://wallarium.github.io/wallarium/wallarium-repository.rpm
sudo dnf install wallarium wallarium-web
```

Прежде чем принять ключ, dnf его покажет: сравните отпечаток с названным в
[README](../../../README.ru.md#быстрый-старт).

**Arch, CachyOS и другие с pacman 6.1 или новее:** установите пакет, допишите в конец `/etc/pacman.conf` строку
`Include = /etc/pacman.d/wallarium.conf` и установите Wallarium:

```sh
curl -fLO https://wallarium.github.io/wallarium/wallarium-repository.pkg.tar.zst
sudo pacman -U ./wallarium-repository.pkg.tar.zst
sudo pacman -Syu wallarium wallarium-web
```

База репозитория подписана, в ней лежит подпись каждого пакета, и pacman проверяет обе.

Файл источника (`/etc/apt/sources.list.d/wallarium.sources`, `/etc/yum.repos.d/wallarium.repo` или
`/etc/pacman.d/wallarium.conf`) можно менять: обновления оставят ваш вариант и ни о чём не спросят, а если
сменится адрес, положат новый файл рядом: `wallarium.sources.dpkg-dist`, `wallarium.repo.rpmnew` или
`wallarium.conf.pacnew`. Если обновления Wallarium перестали приходить, поищите новый адрес там. Чтобы убрать
репозиторий, удалите пакет `wallarium-repository`, а не этот файл.

`wallarium-web` нужен для веб-обоев; если они не нужны, не ставьте его. Он приносит браузерную среду,
подходящую установленной версии, — и тогда, когда следующей версии понадобится другая.

Файлы deb и rpm лежат и на [странице выпусков](https://github.com/wallarium/wallarium/releases/latest).
Поставленные оттуда, они сами не обновляются.

## Что делают пакеты

Всё ставится в `/usr`: движок и вспомогательные программы — в `/usr/lib/wallarium`, команды `wallarium`,
`wallarium-picker`, `wallarium-tray` и `wallarium-session` — в `/usr/bin`, пользовательский юнит systemd
`wallarium.service` (не включён), пункты меню для окна выбора и трея, расширение GNOME Shell и тип обоев для
KDE Plasma. FFmpeg, загрузчик Vulkan и остальные зависимости добавит менеджер пакетов.

Сами пакеты ничего не запускают. Позже само запускается одно: при следующем входе в Cinnamon, MATE или XFCE
на X11 службу запускает `/etc/xdg/autostart/wallarium.desktop`. В других сеансах запуск
[настраиваете вы](#запуск-вместе-с-сеансом). При обновлении работающая служба обоев перезапускается, и обои
на мгновение пропадают.

Два файла лежат в `/etc`. Обновления о них не спрашивают, а своим изменениям надёжнее быть в другом месте:

| Файл | Ваши изменения |
|---|---|
| `/etc/xdg/autostart/wallarium.desktop` | скопируйте в `~/.config/autostart/wallarium.desktop` и правьте копию; `Hidden=true` в ней отключает автозапуск |
| `/etc/apparmor.d/wallarium` (только deb) | правила — в `/etc/apparmor.d/local/wallarium`, затем `sudo apparmor_parser -r /etc/apparmor.d/wallarium` |

Если вы изменили сам файл в `/etc`, ничего не пропадёт. Изменённый автозапуск остаётся, поэтому выключенный вами
останется выключенным; новая версия ложится рядом как `.dpkg-dist` (Ubuntu, Debian), `.rpmnew` (Fedora) или `.pacnew`
(Arch). Профиль AppArmor заменяется, потому что со старым могут не запуститься веб-обои, а ваш сохраняется как
`.dpkg-old`.

- **Ubuntu и веб-обои:** пакет deb приносит профиль AppArmor `/etc/apparmor.d/wallarium`, который
  разрешает движку запускать песочницу браузера. Шаг, [описанный ниже](#веб-обои-в-ubuntu), не нужен,
  а собственные правила Ubuntu для bubblewrap остаются как есть.
- **Fedora:** пакет ставит `ffmpeg-free`: он показывает H.264 через пакет Fedora `openh264`, но не HEVC.
  Для HEVC замените его полным FFmpeg из RPM Fusion:

  ```sh
  sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
  sudo dnf swap ffmpeg-free ffmpeg --allowerasing
  ```

**В GNOME** до первого запуска сделайте ещё один шаг, иначе обои не появятся: выйдите из сеанса и войдите
снова, чтобы GNOME нашёл расширение Wallarium, и включите его командой
`gnome-extensions enable wallarium@wallarium.github.io` ([подробнее о GNOME](#gnome)).

Дальше — [Первый запуск](#первый-запуск).

## Arch Linux: сборка по рецепту

В AUR пакеты пока не опубликованы. Их рецепты лежат в этом репозитории в `packaging/aur/` — для тех, кому
`makepkg` удобнее репозитория:

- **`wallarium-bin`** — готовая сборка выпуска.
- **`wallarium-git`** — собирает свежий `main` из исходников (это небыстро; нужен `cargo`).
- **`wallarium-cef158-bin`** — среда CEF для веб-обоев.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium/packaging/aur/wallarium-bin && makepkg -si
```

Если позже подключить репозиторий, его пакет заменит `wallarium-bin`.

Дальше — [Первый запуск](#первый-запуск).

## Архив релиза (Ubuntu, Debian, Fedora, Arch)

[Одна команда](#одна-команда) с `--home` сама скачает, проверит и поставит архив;
ниже — то же самое вручную.

Архив работает на дистрибутивах x86-64 с **glibc 2.39 или новее**: Ubuntu 24.04 и новее, Debian 13
и новее, актуальные Fedora и Arch и основанные на них. Веб-обоям в Ubuntu нужен
[ещё один шаг](#веб-обои-в-ubuntu). Свою версию покажет
`getconf GNU_LIBC_VERSION`; установщик её тоже проверяет. На Debian 12, Ubuntu 22.04 и
дистрибутивах с musl, например Alpine, архив не работает; на системах со старой glibc
[соберите программу из исходников](../../../README.ru.md#сборка-из-исходников).

Аппаратное декодирование видео использует библиотеки FFmpeg вашего дистрибутива: поддерживаются
FFmpeg 6, 7, 8 и 9, они ставятся вместе с пакетом `ffmpeg`. С другой версией FFmpeg видео тоже
показывается, но декодируется на процессоре.

Скачайте `wallarium-0.1.0-x86_64-linux.tar.zst` и лежащий рядом файл `.sha256` со
[страницы выпусков](https://github.com/wallarium/wallarium/releases/latest). Затем:

```sh
sha256sum -c wallarium-0.1.0-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-0.1.0-x86_64-linux.tar.zst
cd wallarium-0.1.0-x86_64-linux
./install.sh
```

Установщик работает в домашнем каталоге без прав root. Для установки требуется абсолютный
`XDG_RUNTIME_DIR`. Ему нужен `python3`, а для браузерной среды — `bzip2`, `strip` (binutils)
и `curl` или `wget`. Сначала установщик проверяет их и остальные системные зависимости и перечисляет
всё, чего не хватает, а затем:

- скачивает браузерную среду CEF 158.0.7 для веб-обоев (около 340 МБ), проверяет её SHA-256 и
  распаковывает в `~/.local/share/wallarium/runtime/` (пропустить — `--no-cef`);
- кладёт движок и вспомогательные программы в каталог с номером версии внутри
  `~/.local/opt/wallarium/releases/`;
- ставит запускатель службы `~/.local/bin/wallarium-session` и пользовательский юнит systemd
  `~/.config/systemd/user/wallarium.service`;
- добавляет в меню приложений **Wallarium** (окно выбора) и **Wallarium (значок в трее)**, а в KDE
  Plasma — тип обоев **Wallarium**; кладёт расширение Wallarium для GNOME Shell;
- записывает сведения об установке в `~/.local/share/wallarium/install.json`;
- создаёт ссылки на `wallarium`, `wallarium-picker` и `wallarium-tray` в `~/.local/bin`;
- в сеансе Wayland запускает службу и трей (`--no-start` это пропускает;
  `--niri-autostart` также добавляет трей в конфигурацию niri).

Если обои, которые стояли раньше, не могут запуститься (их папка удалена или веб-обои недоступны),
установка всё равно доводится до конца, а в конце названы монитор и причина.

**В GNOME** после первой установки выйдите из сеанса и войдите снова, затем включите расширение командой
`gnome-extensions enable wallarium@wallarium.github.io` ([подробнее о GNOME](#gnome)).

`./install.sh --help` перечисляет все параметры. Убедитесь, что `~/.local/bin` есть в `PATH`,
или вызывайте запускатель по полному пути.

## Веб-обои: среда CEF

Сцены и видео работают и без неё. Веб-обои работают в Chromium Embedded Framework, причём нужна
именно версия **CEF 158.0.7** (системный пакет `cef` вашего дистрибутива — другой версии и не
подойдёт). Если среды нет, окно выбора помечает веб-обои
как недоступные и пишет, какой пакет установить; после установки перезапустите службу обоев.

- **Пакеты:** выполните [команду установки](#одна-команда) с `--web` или установите пакет `wallarium-web`.
- **Файлы со [страницы выпусков](https://github.com/wallarium/wallarium/releases):** установите
  `wallarium-cef158` из того же выпуска, что и `wallarium`.
- **Рецепт:** соберите `wallarium-cef158-bin`, необязательную зависимость `wallarium-bin` и `wallarium-git`.
- **Архив релиза:** `install.sh` ставит её, если вы не передали `--no-cef`; чтобы добавить её
  позже, запустите его ещё раз без этого флага (`--cef-archive FILE` берёт уже скачанный архив).
  Вручную её стоит ставить, только если нужно своё расположение:

  1. Скачайте `cef_binary_158.0.7+g8900448+chromium-158.0.8127.108_linux64_minimal.tar.bz2` с
     <https://cef-builds.spotifycdn.com/index.html> (Linux 64-bit, версия 158.0.7, «Minimal
     Distribution»).
  2. Скопируйте файлы среды в один плоский каталог, например `~/.local/opt/wallarium/cef158`:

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
     chmod -R go-w "$D"
     ```

     Копируйте настоящие файлы, а не символические ссылки, и оставьте каталог доступным для записи
     только вам: Wallarium отказывается от среды, которую мог бы изменить кто-то другой.
  3. Добавьте каталог в `~/.local/share/wallarium/install.json` как `"cef_runtime"` (абсолютный
     путь, например `"cef_runtime": "/home/you/.local/opt/wallarium/cef158"`) и перезапустите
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
графического сеанса. Попросите композитор запускать её при входе, как показано ниже. Тогда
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

**Hyprland** (`~/.config/hypr/hyprland.lua`):

```lua
hl.on("hyprland.start", function()
    hl.exec_cmd("wallarium-session start")
    hl.exec_cmd("wallarium-tray --wait-for-host 30")
end)

hl.layer_rule({
    name    = "wallarium",
    match   = { namespace = "^wallarium$" },
    no_anim = true,
})
```

Правило для слоя нужно потому, что Hyprland плавно проявляет каждый новый фон: без него при каждой
смене обоев на мгновение проступает собственный фон Hyprland. Hyprland 0.57 читает только
`hyprland.lua`; более старому выпуску, который ещё использует `hyprland.conf`, нужны такие строки
(не проверено):

```ini
exec-once = wallarium-session start
exec-once = wallarium-tray --wait-for-host 30
```

**Sway** (`~/.config/sway/config`):

```
exec wallarium-session start
exec wallarium-tray --wait-for-host 30
```

Ещё удалите или закомментируйте строку `output * bg ...` из стандартной конфигурации Sway. Она
запускает `swaybg`, который закрывает Wallarium после каждого `swaymsg reload`.

**labwc** (`~/.config/labwc/autostart`) и другие композиторы на wlroots с файлом автозапуска:

```sh
wallarium-session start
wallarium-tray --wait-for-host 30 &
```

Команда одна для любого рабочего стола: она передаёт службе дисплей вашего сеанса и запускает её.
Когда вы выходите из сеанса, служба завершается сама. (`wallarium-session session` из прежних
версий этого руководства делает то же самое.)

**KDE Plasma:** создайте `~/.config/autostart/wallarium-plasma.desktop` с абсолютным путём к запускателю
(замените `/home/you`; у пакетов AUR, deb и rpm это `/usr/bin/wallarium-session`):

```ini
[Desktop Entry]
Type=Application
Name=Wallarium
Exec=/home/you/.local/bin/wallarium-session start
OnlyShowIn=KDE;
```

Если нужен значок в трее, создайте рядом `wallarium-tray.desktop` с теми же строками,
`Name=Wallarium tray` и `Exec=/home/you/.local/bin/wallarium-tray --wait-for-host 30` (у пакетов —
`/usr/bin/wallarium-tray`). Если вы ставили архив релиза, не добавляйте трей из списка приложений
в «Параметрах системы»: туда копируется путь установленной версии, а обновление её удаляет.

Plasma рисует на рабочем столе свою картинку, значки и виджеты. Чтобы значки были видны поверх
обоев, откройте настройки Wallarium и нажмите **«Показывать значки поверх обоев»**: каждый рабочий
стол, на всех мониторах и во всех комнатах, получит тип обоев Plasma **Wallarium** (его добавляют
установщик и пакеты). **«Вернуть прежние обои Plasma»** отдаст каждому столу то, что на нём было. Чтобы
включить только один монитор или комнату, щёлкните их рабочий стол правой кнопкой, откройте «Настроить
рабочий стол и обои» и выберите тип там. При первом выборе этого типа окно настроек рабочего стола закроется само, выбор
сохраняется. При любом другом типе обои закрывают значки, и окно выбора говорит об этом на странице
мониторов. Если обои при этом реагируют на мышь, они забирают и правый щелчок: меню рабочего стола не
открывается. Тогда выберите тип в **«Параметры системы» → «Обои»**. Пока Wallarium не запущен, рабочий стол с типом Wallarium чёрный. Перед удалением
Wallarium выберите другой тип.

### GNOME

**GNOME 49 или новее, Wayland.** GNOME не даёт программам рисовать позади окон,
поэтому в комплекте Wallarium есть небольшое расширение GNOME Shell: оно ставит туда окно обоев и
сообщает, какие мониторы закрыты окнами. Архив релиза и собственная сборка ставят его вам
(`~/.local/share/gnome-shell/extensions/wallarium@wallarium.github.io`), пакеты AUR, deb и rpm — для всех
пользователей
(`/usr/share/gnome-shell/extensions/wallarium@wallarium.github.io`).

Что проверено: рабочий стол целиком — в GNOME 50 с одним монитором (Ubuntu 26.04 в виртуальной
машине); расширение с двумя виртуальными мониторами, разным расположением и масштабом — в GNOME 49,
50 и 51. Несколько настоящих мониторов и настоящее железо ещё не проверялись.

1. Один раз выйдите из сеанса и войдите снова: новые расширения GNOME находит только при входе. То
   же нужно после обновления, которое меняет расширение.
2. Включите его в терминале командой `gnome-extensions enable wallarium@wallarium.github.io` или в
   приложении «Расширения», если оно есть (в Ubuntu по умолчанию его нет).
3. Запустите службу командой `wallarium-session start` и выберите обои.
4. Чтобы служба стартовала вместе с сеансом, создайте
   `~/.config/autostart/wallarium-gnome.desktop` (замените `/home/you`; у пакетов AUR, deb и rpm путь —
   `/usr/bin/wallarium-session`):

   ```ini
   [Desktop Entry]
   Type=Application
   Name=Wallarium session
   Exec=/home/you/.local/bin/wallarium-session start
   OnlyShowIn=GNOME;
   NoDisplay=true
   ```

5. Если нужен значок в трее, создайте рядом `wallarium-gnome-tray.desktop` с теми же строками,
   `Name=Wallarium tray` и `Exec=/home/you/.local/bin/wallarium-tray --wait-for-host 30` (у пакетов —
   `/usr/bin/wallarium-tray`). GNOME показывает значки в трее только с расширением «AppIndicator and
   KStatusNotifierItem Support»; в Ubuntu оно включено сразу.

Значки рабочего стола остаются над обоями. Если они включены, как в Ubuntu, обои не реагируют на
мышь. Без значков реагируют, но тогда обои, которым нужна мышь, забирают и правый щелчок: меню
рабочего стола GNOME над ними не открывается. В обзоре и на экране блокировки виден фон GNOME.

### Cinnamon, MATE, XFCE

**X11, экспериментально:** пакеты AUR, deb и rpm ставят для этих рабочих столов
элемент автозапуска. С архивом релиза создайте `~/.config/autostart/wallarium.desktop` сами,
с абсолютным путём к запускателю (замените `/home/you`):

```ini
[Desktop Entry]
Type=Application
Name=Wallarium session
Exec=/home/you/.local/bin/wallarium-session start
OnlyShowIn=X-Cinnamon;XFCE;MATE;
NoDisplay=true
```

`--wait-for-host 30` позволяет трею подождать появления панели до 30 секунд. Если панели, которая
показывает значки в трее, нет, трей завершается с кодом 3 и сообщением; так и задумано, а окно
выбора по-прежнему доступно из меню приложений.

## Обновление

- **Пакеты из репозитория** приходят с обновлениями системы (`apt upgrade`, `dnf upgrade`, `pacman -Syu` или
  центр приложений). Служба обоев, если она работает, перезапускается сама. Значок в трее и открытое окно
  выбора остаются прежней версии, пока вы не запустите их заново или не войдёте в сеанс снова.
  В Arch вскоре после выхода новой версии Wallarium `pacman -Syu` может остановиться с сообщением
  `wallarium: signature from … is invalid`. База и её подпись — два файла, и GitHub разрешает кэшам хранить каждый
  из них до десяти минут (`max-age=600`), поэтому в это время старый файл может прийти вместе с новым. Тогда
  pacman останавливает **всё** обновление, а не только Wallarium, и ничего не меняет. Повторите через несколько
  минут. Если ждать нельзя, на время обновления поставьте `#` перед строкой
  `Include = /etc/pacman.d/wallarium.conf` в `/etc/pacman.conf`.
- **Домашний каталог:** выполните [ту же команду](#одна-команда), что и при установке. Установщик остановит
  работающую службу, переключится на новую версию, оставит предыдущую рядом и снова запустит службу, если она
  работала. Вручную: скачайте новый архив и запустите его `install.sh`; чтобы вернуться, запустите
  `install.sh` предыдущего архива. Браузерная среда прежней версии удаляется, когда ею не пользуется ни одна
  из двух оставленных версий.
- **Рецепт:** пересоберите пакет из нового рецепта (`makepkg -si`): до этого остановите службу
  (`systemctl --user stop wallarium.service`), после — запустите (`wallarium-session start`). Веб-обоям в
  Wallarium 0.1.0 нужен `wallarium-cef158-bin`; старую среду удалите командой
  `sudo pacman -R wallarium-cef135-bin`.

Файл настроек `~/.config/wallarium/config.toml` сохраняется между версиями. Если изменился формат того, что служба
помнит для себя, старый файл откладывается как `<name>.old-v<N>`, и эта часть начинается с чистого листа. В версии
0.1.0 и раньше файла настроек не было: после обновления с них обои нужно выбрать заново.
Библиотеку Steam Wallarium никогда не трогает.

## Удаление

1. Уберите добавленные строки автозапуска.
2. `curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --remove` остановит службу и удалит
   пакеты, репозиторий с его ключом и копию в домашнем каталоге. Настройки и выбранные обои останутся. Вручную:
   **Ubuntu, Debian:** `sudo apt purge wallarium wallarium-web wallarium-cef158 wallarium-repository`.
   **Fedora:** `sudo dnf remove wallarium wallarium-web wallarium-cef158 wallarium-repository`. Ключ остаётся в rpm;
   его убирает `sudo rpmkeys --delete ОТПЕЧАТОК`.
   **Arch:** `sudo pacman -Rn wallarium wallarium-web wallarium-cef158 wallarium-repository` (по рецепту:
   `wallarium-bin` или `wallarium-git`). Строка в `/etc/pacman.conf` уходит вместе с пакетом.
   **Архив релиза:** запустите `./uninstall.sh` из архива. Он остановит службу и удалит выпуски,
   запускатель, юнит, runtime-хранилище, пункты меню, значки и среду CEF, а каталоги типа обоев Plasma и
   расширения GNOME — целиком, вместе с вашими правками в них. `./uninstall.sh --purge` удалит также настройки и сохранённые обои.
3. По желанию удалите настройки и сохранённое состояние: `~/.config/wallarium`,
   `~/.cache/wallarium`, `~/.local/share/wallarium` и `~/.local/state/wallarium`.
   После остановки службы можно также удалить её runtime-хранилище
   `$XDG_RUNTIME_DIR/wallarium/store` и хранилище прежних версий `~/.local/state/wallarium-store`,
   которое больше не используется.

## Установка собственной сборки

После [сборки из исходников](../../../README.ru.md#сборка-из-исходников) установите сборку как
пользовательскую службу и добавьте окно выбора и трей. Команды выполняются из каталога
репозитория; `engine-install` и `gui-install` принимают `--dry-run`, чтобы сначала показать план.

```sh
# Движок, вспомогательные программы, запускатель и пользовательский юнит systemd; запускает службу.
python3 tools/package.py engine-install --release-dir wallarium-dev \
  --from-target target/release --start

# Окно выбора, трей, тип обоев Plasma и расширение GNOME из того же выпуска; добавьте
# --niri-autostart, чтобы трей запускался с niri.
REL=~/.local/opt/wallarium/releases/wallarium-dev
python3 tools/package.py gui-bundle --release-dir "$REL" \
  --target-dir target/release --data-dir crates/wlr-gui/data
python3 tools/package.py gui-install --release-dir "$REL"
```

Чтобы включить веб-обои, добавьте к `engine-install` `--cef-runtime /absolute/path/to/cef158`
(как устроен каталог, см. [Среда CEF](#веб-обои-среда-cef)). Для более новой сборки снова
запустите `engine-install` с новым именем `--release-dir`; `gui-uninstall` убирает пункты меню,
тип обоев Plasma и расширение GNOME, кроме файлов, которые вы изменили.
