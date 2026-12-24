# Установка Wallarium

[English](../install.md) | Русский

- [Одна команда](#одна-команда)
- [Перед началом](#перед-началом)
- [Первый запуск](#первый-запуск)
- [Запуск вместе с сеансом](#запуск-вместе-с-сеансом): [niri](#niri), [Hyprland](#hyprland), [Sway](#sway), [labwc](#labwc),
  [KDE Plasma](#kde-plasma), [GNOME](#gnome), [Cinnamon, MATE, XFCE](#cinnamon-mate-xfce)
- [Веб-обои](#веб-обои)
- [Обновление](#обновление) и [переход с 0.1.0](#переход-с-010)
- [Удаление](#удаление)
- Подробности: [подключение репозитория вручную](#подключение-репозитория-вручную), [что делают пакеты](#что-делают-пакеты)

Установка из архива, через PKGBUILD и из собственной сборки описана на странице [«Установка вручную»](install-manual.md).

## Одна команда

Откройте терминал на рабочем столе и выполните от своего имени, без `sudo`:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

Скрипт показывает план и запрашивает подтверждение. Права root он запросит сам, если они понадобятся. Команду можно выполнять повторно:
она обновит Wallarium и сохранит настройки.

| Ваша система (x86-64) | Что произойдёт | Обновления |
|---|---|---|
| Ubuntu 24.04 и новее, Debian 13 и новее, Fedora 44, Arch и системы на их основе | подключается подписанный репозиторий Wallarium и устанавливаются пакеты | вместе с обновлениями системы |
| другие дистрибутивы с glibc 2.39 или новее; `/usr` только для чтения, как в Fedora Silverblue и SteamOS; нет прав root | архив устанавливается в домашний каталог | повторный запуск команды |

- **В Arch** выполняется `pacman -Syu`, поэтому обновится вся система: частичные обновления Arch не поддерживает.
- **Нет `curl`,** как в свежих Ubuntu и Debian: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`
- **Чтобы проверить скрипт перед запуском,** скачайте его, прочитайте и выполните `sh install.sh`.
- **Если Wallarium установлен из архива,** команда заменит его пакетами и сохранит настройки. Чтобы продолжить использовать архив, добавляйте `--home`. Вместе с архивом
  удаляются ваши изменения в расширении GNOME и типе обоев Plasma, поэтому сначала сохраните их.

Параметры пишутся после `sh -s --`, например `curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --no-web`:

| Параметр | Значение |
|---|---|
| `--web`, `--no-web` | установить с веб-обоями или без них, не спрашивая; с `--web` их можно добавить позже |
| `--home` | установить в домашний каталог; установленные пакеты Wallarium нужно удалить заранее |
| `--remove` | удалить Wallarium и его репозиторий; настройки и выбранные обои останутся |
| `--yes` | не запрашивать подтверждение |
| `--dry-run` | только показать план |

Без терминала, например из скрипта, команда не задаёт вопросов: при первой установке веб-обои включены, при обновлении выбор сохраняется.

## Перед началом

1. **Установите Wallpaper Engine в Steam.** Запускать его не нужно, Wallarium использует только его файлы. Если кнопки установки нет,
   откройте в настройках Steam раздел «Совместимость» и включите Steam Play для всех остальных продуктов. После установки в библиотеке Steam появится папка `steamapps/common/wallpaper_engine`.
2. **Подпишитесь на обои** в [Мастерской](https://steamcommunity.com/app/431960/workshop/) и дождитесь загрузки.

Wallarium автоматически находит Steam, в том числе из Flatpak и Snap, и все папки его библиотеки.

При установке пакетов все зависимости, кроме драйвера NVIDIA, ставятся автоматически. Для установки в домашний каталог нужны `tar`, `zstd`, Python 3.9 или новее, пользовательский сеанс systemd с cgroup v2 и
пакеты из таблицы:

| Дистрибутив | Пакеты |
|---|---|
| Arch, CachyOS, EndeavourOS, Manjaro | `vulkan-icd-loader`, драйвер Vulkan (`vulkan-intel`, `vulkan-radeon` или `nvidia-utils`), `ffmpeg`, `bubblewrap`, `libpulse` |
| Debian, Ubuntu | `libvulkan1`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg`, `bubblewrap`, `libpulse0`, `bzip2`, `binutils` |
| Fedora | `vulkan-loader`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg-free` с `openh264` для H.264 или `ffmpeg` из RPM Fusion ещё и для HEVC, `bubblewrap`, `pulseaudio-libs`, `bzip2`, `binutils` |

Поддерживаются PulseAudio и PipeWire. `ffmpeg`, `ffprobe` и `bwrap` должны находиться в `/usr/bin`, владелец —
root; копии из домашнего каталога не используются.

## Первый запуск

1. **Только в GNOME:** выйдите из сеанса, войдите снова и выполните `gnome-extensions enable wallarium@wallarium.github.io`.
2. Откройте **Wallarium** из меню приложений или командой `wallarium-picker`. Если служба обоев не запущена, окно запустит её автоматически.
3. Мастер настройки состоит из 4 шагов: библиотека обоев, ресурсы Wallpaper Engine, монитор и первые обои. Библиотеку и ресурсы
   он находит в Steam автоматически. В конце нажмите **Поставить на …**.
4. [Настройте запуск вместе с сеансом](#запуск-вместе-с-сеансом).

Если список обоев в мастере пуст, завершите его и выберите обои в библиотеке.

В KDE Plasma обои закрывают значки рабочего стола. [Как их вернуть](#kde-plasma).

## Запуск вместе с сеансом

При выходе из сеанса Wallarium завершается. Чтобы обои запускались при входе, добавьте в автозапуск команду:

```sh
wallarium-session start
```

Она одинакова для всех рабочих столов. Значок в трее запускает вторая команда, `wallarium-tray --wait-for-host 30`. Она ждёт запуска панели до 30 секунд.
Если значок не нужен, не добавляйте её. Автозапуск сработает при следующем входе, а сейчас откройте Wallarium из меню.

При установке в домашний каталог команды находятся в `~/.local/bin`. Если этой папки нет в `PATH`, указывайте в примерах ниже полный путь,
например `/home/you/.local/bin/wallarium-session`, а в терминале сначала выполните `PATH=~/.local/bin:$PATH`.

### niri

В `~/.config/niri/config.kdl`:

```kdl
spawn-at-startup "wallarium-session" "start"
spawn-at-startup "wallarium-tray" "--wait-for-host" "30"
```

Чтобы обои были видны в обзоре (overview), добавьте правило для слоя. Символы `^` и `$` обязательны:
для ввода мыши Wallarium использует отдельную невидимую поверхность `wallarium-input`, и без них правило
сработает и для неё.

```kdl
layer-rule {
    match namespace="^wallarium$"
    place-within-backdrop true
}
```

### Hyprland

В `~/.config/hypr/hyprland.lua`:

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

Правило для слоя отключает анимацию появления: без него при смене обоев на мгновение виден
стандартный фон Hyprland. Hyprland 0.57 использует только `hyprland.lua`. Для более старых версий
с `hyprland.conf` добавьте такие строки (не проверено):

```ini
exec-once = wallarium-session start
exec-once = wallarium-tray --wait-for-host 30
```

### Sway

В `~/.config/sway/config`:

```
exec wallarium-session start
exec wallarium-tray --wait-for-host 30
```

Ещё удалите строку `output * bg ...` из стандартной конфигурации. Она запускает `swaybg`, который перекрывает обои Wallarium после каждого `swaymsg reload`.

### labwc

В `~/.config/labwc/autostart`. Для других композиторов на wlroots с файлом автозапуска команды те же:

```sh
wallarium-session start
wallarium-tray --wait-for-host 30 &
```

### KDE Plasma

Сначала проверьте, что `command -v wallarium-session` выводит путь. Затем выполните в терминале команды ниже. Первый `printf` добавляет в автозапуск Wallarium,
второй — значок в трее.

```sh
mkdir -p ~/.config/autostart
printf '[Desktop Entry]\nType=Application\nName=Wallarium\nExec=%s start\nOnlyShowIn=KDE;\n' \
  "$(command -v wallarium-session)" >~/.config/autostart/wallarium-plasma.desktop
printf '[Desktop Entry]\nType=Application\nName=Wallarium tray\nExec=%s --wait-for-host 30\nOnlyShowIn=KDE;\n' \
  "$(command -v wallarium-tray)" >~/.config/autostart/wallarium-tray.desktop
```

Если Wallarium установлен в домашний каталог, не добавляйте значок через список приложений в «Параметрах системы»: сохранится путь к текущей версии, и после
обновления он перестанет работать.

**Значки рабочего стола.** Обои перекрывают значки и виджеты Plasma. Чтобы показать их поверх обоев, откройте в Wallarium **Настройки →
Значки рабочего стола в KDE Plasma** и нажмите **Показывать значки поверх обоев**.

- На всех мониторах и во всех комнатах будет выбран тип обоев Plasma **Wallarium**. Кнопка **Вернуть прежние обои Plasma** отменяет изменение.
- Чтобы изменить только один монитор или комнату, щёлкните рабочий стол правой кнопкой, откройте «Настроить рабочий стол и обои» и выберите тип там.
  При первом выборе окно настроек закроется, но изменение сохранится.
- Если контекстное меню не открывается, щелчок перехватывают обои. Выберите тип в **«Параметры системы» → «Обои»**.
- С этим типом обои не реагируют на мышь. Если служба Wallarium не запущена, рабочий стол чёрный.

### GNOME

GNOME 49, 50 или 51 на Wayland. GNOME не позволяет программам рисовать под окнами, поэтому Wallarium использует расширение GNOME Shell из комплекта. Если оно уже включено, перейдите к шагу 3.

1. Выйдите из сеанса и войдите снова: GNOME загружает новые расширения только при входе. Это нужно и после обновления расширения.
2. Включите его командой `gnome-extensions enable wallarium@wallarium.github.io` или в приложении «Расширения», если оно есть.
3. Проверьте, что `command -v wallarium-session` выводит путь, и выполните в терминале команды ниже. Первый `printf` добавляет в автозапуск Wallarium,
   второй — значок в трее.

   ```sh
   mkdir -p ~/.config/autostart
   printf '[Desktop Entry]\nType=Application\nName=Wallarium\nExec=%s start\nOnlyShowIn=GNOME;\n' \
     "$(command -v wallarium-session)" >~/.config/autostart/wallarium-gnome.desktop
   printf '[Desktop Entry]\nType=Application\nName=Wallarium tray\nExec=%s --wait-for-host 30\nOnlyShowIn=GNOME;\n' \
     "$(command -v wallarium-tray)" >~/.config/autostart/wallarium-gnome-tray.desktop
   ```

GNOME показывает значки в трее только с расширением «AppIndicator and KStatusNotifierItem Support». В Ubuntu оно включено по умолчанию.

- **Если значки рабочего стола включены,** как в Ubuntu, они видны поверх обоев, а обои не реагируют на мышь.
- **Если значки выключены,** обои реагируют на мышь, но перехватывают и правый щелчок: контекстное меню рабочего стола не открывается.
- **В обзоре и на экране блокировки** показывается фон GNOME.

Проверено: полный сеанс — в GNOME 50 с одним монитором в виртуальной машине; расширение — в GNOME 49, 50 и 51 с двумя виртуальными мониторами.

### Cinnamon, MATE, XFCE

Экспериментальная поддержка, X11. При установке пакетов Wallarium запускается при входе автоматически. После установки в домашний каталог выполните команды из раздела
[KDE Plasma](#kde-plasma), заменив `OnlyShowIn=KDE;` на `OnlyShowIn=X-Cinnamon;XFCE;MATE;`.

## Веб-обои

Для веб-обоев нужен браузер CEF: 120 МБ загрузки при установке пакетов или 340 МБ при установке в домашний каталог. Установщик предлагает его при установке. Чтобы добавить его позже:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --web
```

Если Wallarium установлен в домашний каталог, вместо `--web` укажите `--home --web`. Затем перезапустите службу: `systemctl --user restart wallarium.service`. При установке из пакетов
`--no-web` удаляет браузер.

Системный пакет `cef` не подойдёт: нужна другая версия. Как использовать браузер из другого каталога, описано в разделе
[«Браузер в своей папке»](install-manual.md#браузер-в-своей-папке).

Кроме того, `/bin`, `/lib`, `/lib64` и `/sbin` должны быть ссылками на каталоги в `/usr` (merged `/usr`). Так устроены почти все современные дистрибутивы.

### Веб-обои в Ubuntu

Этот шаг нужен только при установке в домашний каталог. При установке из пакетов ничего делать не нужно.

В Ubuntu 24.04 и 26.04 веб-обои не запускаются, пока вы не добавите профиль AppArmor. На сцены и видео
это не влияет. Ubuntu ограничивает user namespaces для непривилегированных программ, а
на них основана песочница веб-обоев (bubblewrap и Chromium внутри него). Профиля
Ubuntu `bwrap-userns-restrict`, включённого в 26.04, недостаточно: bubblewrap с ним запускается, а
Chromium внутри — нет. `install.sh` проверяет песочницу и предупреждает, если она не работает.

Этот профиль разрешает user namespaces для bubblewrap и запущенных в нём процессов:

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

Это снижает безопасность: любая программа любого пользователя сможет получить user namespaces через `bwrap`,
а Ubuntu ограничивает их для защиты от уязвимостей ядра. В 26.04 также отключается
стандартный профиль Ubuntu для всего, что запущено через `bwrap`. Чтобы отменить изменения, выполните
`sudo apparmor_parser -R /etc/apparmor.d/wallarium-bwrap`, удалите этот файл и ссылку в
`/etc/apparmor.d/disable/` и перезагрузитесь.

## Обновление

**Пакеты** обновляются вместе с системой: через `apt upgrade`, `dnf upgrade`, `pacman -Syu` или центр приложений. Служба обоев перезапускается автоматически,
поэтому обои на мгновение пропадают. Окно и значок в трее обновятся после повторного входа в сеанс.

**При установке в домашний каталог** выполните [команду](#одна-команда) ещё раз. Если для вашей системы есть пакеты, добавьте `--home`. Предыдущая версия сохраняется на диске.

Ваши настройки, `~/.config/wallarium/config.toml`, сохраняются. Если изменился формат служебного файла, старый файл переименовывается
в `<name>.old-v<N>`. Библиотеку Steam Wallarium не изменяет.

<details>
<summary><b>В Arch: «signature from … is invalid»</b></summary>

В Arch вскоре после выхода новой версии Wallarium `pacman -Syu` может остановиться с сообщением
`wallarium: signature from … is invalid`. База репозитория и её подпись — отдельные файлы, и кэш GitHub хранит каждый
из них до 10 минут (`max-age=600`). В это время можно получить новую базу со старой подписью. Тогда
pacman отменяет **всё** обновление, а не только Wallarium, и ничего не меняет. Повторите через 10
минут. Если ждать нельзя, на время обновления поставьте `#` перед строкой
`Include = /etc/pacman.d/wallarium.conf` в `/etc/pacman.conf`.

</details>

### Переход с 0.1.0

1. Выполните [команду](#одна-команда). Она заменит архив или пакеты 0.1.0. Пакет `wallarium-git`,
   [собранный по рецепту](install-manual.md#arch-linux-сборка-по-рецепту), нужно сначала удалить. После этого Wallarium будет обновляться вместе с системой.
2. Выйдите из сеанса и войдите снова. В GNOME при этом загрузится новая версия расширения.
3. Заново выберите обои и настройки. Теперь они хранятся в [одном файле](configuration.md#файл-настроек) и сохраняются при обновлениях. Некоторые сцены, которые не поддерживались в 0.1.0, например DOOM Visualizer, теперь работают.
4. Если Wallarium уже добавлен в автозапуск, ничего менять не нужно: прежние пути и команда `wallarium-session session` работают. Если нет,
   [добавьте его](#запуск-вместе-с-сеансом): Wallarium завершается вместе с сеансом.

Скорость и реакция на мышь теперь общие для всех мониторов с одними и теми же обоями. Свойства обоев, например цвета, можно задать для каждого монитора.

## Удаление

1. Если в KDE Plasma включены значки поверх обоев, нажмите в настройках Wallarium **Вернуть прежние обои Plasma**.
2. Выполните:

   ```sh
   curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --remove
   ```

3. Удалите добавленные строки автозапуска; в Plasma и GNOME — `rm ~/.config/autostart/wallarium-*.desktop`.

Настройки сохранятся. Чтобы удалить и их, удалите папки `~/.config/wallarium`, `~/.cache/wallarium`,
`~/.local/share/wallarium` и `~/.local/state/wallarium`.

Удаление без скрипта описано в разделе [«Удаление вручную»](install-manual.md#удаление-вручную).

## Подключение репозитория вручную

[Команда установки](#одна-команда) делает всё это автоматически. Пакет `wallarium-repository` добавляет адрес репозитория и ключ его
подписи. Если они изменятся, новые придут с обновлением этого пакета.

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

dnf покажет ключ перед импортом: сравните отпечаток с указанным в
[README](../../../README.ru.md#быстрый-старт).

**Arch, CachyOS и другие с pacman 6.1 или новее:** третья команда добавит в `/etc/pacman.conf` строку
`Include = /etc/pacman.d/wallarium.conf`:

```sh
curl -fLO https://wallarium.github.io/wallarium/wallarium-repository.pkg.tar.zst
sudo pacman -U ./wallarium-repository.pkg.tar.zst
sudo /usr/share/libalpm/scripts/wallarium-repository add
sudo pacman -Syu wallarium wallarium-web
```

База репозитория подписана и содержит подписи всех пакетов. pacman проверяет и те и другие.

Файл источника (`/etc/apt/sources.list.d/wallarium.sources`, `/etc/yum.repos.d/wallarium.repo` или
`/etc/pacman.d/wallarium.conf`) можно менять: при обновлениях ваши изменения сохраняются. Если
адрес репозитория изменится, новый файл появится рядом: `wallarium.sources.dpkg-dist`, `wallarium.repo.rpmnew` или
`wallarium.conf.pacnew`. Если обновления Wallarium перестали приходить, проверьте адрес в нём. Чтобы отключить
репозиторий, удалите пакет `wallarium-repository`, а не этот файл.

`wallarium-web` нужен только для веб-обоев. Он устанавливает браузер,
совместимый с текущей версией Wallarium, и обновляется вместе с ней.

Файлы deb и rpm есть и на [странице выпусков](https://github.com/wallarium/wallarium/releases/latest).
При установке оттуда пакеты автоматически не обновляются.

## Что делают пакеты

Файлы устанавливаются в `/usr`: программы — в `/usr/lib/wallarium`, команды `wallarium`,
`wallarium-picker`, `wallarium-tray` и `wallarium-session` — в `/usr/bin`, пользовательский юнит systemd
`wallarium.service` (не включён), пункты меню для окна и трея, расширение GNOME Shell и тип обоев для
KDE Plasma. FFmpeg, загрузчик Vulkan и остальные зависимости устанавливает менеджер пакетов.

При установке пакетов ничего не запускается. При следующем входе в Cinnamon, MATE или XFCE
на X11 службу запустит `/etc/xdg/autostart/wallarium.desktop`. На других рабочих столах автозапуск нужно
[настроить](#запуск-вместе-с-сеансом). При обновлении работающая служба обоев перезапускается, и обои
на мгновение пропадают.

Два файла находятся в `/etc`. Свои изменения лучше вносить не в них, а в отдельные файлы:

| Файл | Ваши изменения |
|---|---|
| `/etc/xdg/autostart/wallarium.desktop` | скопируйте в `~/.config/autostart/wallarium.desktop` и правьте копию; `Hidden=true` в ней отключает автозапуск |
| `/etc/apparmor.d/wallarium` (только deb) | правила — в `/etc/apparmor.d/local/wallarium`, затем `sudo apparmor_parser -r /etc/apparmor.d/wallarium` |

Если вы изменили сам файл в `/etc`, изменения не потеряются. Файл автозапуска при обновлении не заменяется, поэтому отключённый
автозапуск останется отключённым, а новая версия сохраняется рядом как `.dpkg-dist` (Ubuntu, Debian), `.rpmnew` (Fedora) или `.pacnew`
(Arch). Профиль AppArmor заменяется, потому что со старым веб-обои могут не запуститься, а ваша версия сохраняется как
`.dpkg-old`.

- **Ubuntu и веб-обои:** пакет deb устанавливает профиль AppArmor `/etc/apparmor.d/wallarium`, который
  разрешает запуск песочницы браузера. [Дополнительный профиль](#веб-обои-в-ubuntu) не нужен,
  правила Ubuntu для bubblewrap не меняются.
- **Fedora:** пакет устанавливает `ffmpeg-free`. Он поддерживает H.264 через пакет `openh264`, но не HEVC.
  Для HEVC установите полный FFmpeg из RPM Fusion:

  ```sh
  sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
  sudo dnf swap ffmpeg-free ffmpeg --allowerasing
  ```
