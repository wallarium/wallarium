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
- Для любопытных: [подключение репозитория вручную](#подключение-репозитория-вручную), [что делают пакеты](#что-делают-пакеты)

Как поставить архив, пакет по рецепту или свою сборку, написано в [установке вручную](install-manual.md).

## Одна команда

Откройте терминал на рабочем столе и выполните от своего имени, без `sudo`:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

Команда покажет план и спросит, прежде чем что-то менять. Права root, когда понадобятся, она попросит сама. Выполнять её можно сколько угодно раз:
она обновит Wallarium и сохранит ваш выбор.

| Ваша система (x86-64) | Что произойдёт | Обновления |
|---|---|---|
| Ubuntu 24.04 и новее, Debian 13 и новее, Fedora 44, Arch и системы на их основе | подключится подписанный репозиторий Wallarium и поставятся пакеты | вместе с обновлениями системы |
| другие дистрибутивы с glibc 2.39 или новее; `/usr` только для чтения, как в Fedora Silverblue и SteamOS; нет прав root | архив поставится в домашний каталог | та же команда ещё раз |

- **В Arch** выполняется `pacman -Syu`, то есть обновится и остальная система: частичных обновлений Arch не поддерживает.
- **Нет `curl`,** как в свежих Ubuntu и Debian: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`
- **Чтобы сначала прочитать скрипт,** скачайте его, посмотрите и выполните `sh install.sh`.
- **Если раньше вы ставили архив,** команда заменит его пакетами и сохранит настройки. Чтобы остаться на архиве, всегда добавляйте `--home`. Вместе с архивом
  удаляются и ваши правки в расширении GNOME и типе обоев Plasma от Wallarium: сначала скопируйте их.

Параметры пишутся после `sh -s --`, например `curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --no-web`:

| Параметр | Значение |
|---|---|
| `--web`, `--no-web` | с веб-обоями или без них, вместо вопроса; `--web` добавляет их и позже |
| `--home` | ставить в домашний каталог; установленные пакеты Wallarium сначала удалите |
| `--remove` | удалить Wallarium и его репозиторий; настройки и выбранные обои останутся |
| `--yes` | ничего не спрашивать |
| `--dry-run` | только показать план |

В скрипте, без терминала, команда ни о чём не спрашивает: при первой установке ставит и веб-обои, при обновлении оставляет как было.

## Перед началом

1. **Установите Wallpaper Engine в Steam.** Запускать его не придётся, Wallarium нужны только его файлы. Если Steam не предлагает установку,
   откройте в его настройках раздел «Совместимость» и включите Steam Play для всех остальных продуктов. Он установлен, если в библиотеке Steam есть папка `steamapps/common/wallpaper_engine`.
2. **Подпишитесь на обои** в [Мастерской](https://steamcommunity.com/app/431960/workshop/) и дождитесь, пока Steam их скачает.

Wallarium сам находит Steam, в том числе из Flatpak и Snap, и все папки его библиотеки.

Пакеты приносят всё нужное, кроме драйвера видеокарты NVIDIA. Для архива в домашнем каталоге нужны `tar`, `zstd`, Python 3.9 или новее, пользовательский сеанс systemd с cgroup v2 и
ещё это:

| Дистрибутив | Пакеты |
|---|---|
| Arch, CachyOS, EndeavourOS, Manjaro | `vulkan-icd-loader`, драйвер Vulkan (`vulkan-intel`, `vulkan-radeon` или `nvidia-utils`), `ffmpeg`, `bubblewrap`, `libpulse` |
| Debian, Ubuntu | `libvulkan1`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg`, `bubblewrap`, `libpulse0`, `bzip2`, `binutils` |
| Fedora | `vulkan-loader`, `mesa-vulkan-drivers` (или драйвер NVIDIA), `ffmpeg-free` с `openh264` для H.264 или `ffmpeg` из RPM Fusion ещё и для HEVC, `bubblewrap`, `pulseaudio-libs`, `bzip2`, `binutils` |

Звук работает и с PulseAudio, и с PipeWire. `ffmpeg`, `ffprobe` и `bwrap` должны лежать в `/usr/bin` и принадлежать
root; копии из домашнего каталога не используются.

## Первый запуск

1. **Только в GNOME:** выйдите из сеанса, войдите снова и выполните `gnome-extensions enable wallarium@wallarium.github.io`.
2. Откройте **Wallarium** из меню приложений или командой `wallarium-picker`. Окно само запустит службу обоев, если она не работает.
3. Короткий мастер спросит о четырёх вещах: где ваши обои, где общие файлы Wallpaper Engine, какой монитор взять и с каких обоев начать. Первые
   две он находит в Steam сам. В конце нажмите **Поставить на …**.
4. [Настройте запуск вместе с сеансом](#запуск-вместе-с-сеансом).

Если мастеру нечего предложить, завершите его и выберите обои в библиотеке.

В KDE Plasma обои закрывают значки рабочего стола. [Их возвращает одна кнопка](#kde-plasma).

## Запуск вместе с сеансом

Когда вы выходите из сеанса, Wallarium завершается. Чтобы обои вернулись при следующем входе, пусть рабочий стол выполняет одну команду:

```sh
wallarium-session start
```

Она одинакова везде. Значок в трее — вторая команда, `wallarium-tray --wait-for-host 30`: она до 30 секунд ждёт появления панели.
Если значок вам не нужен, пропустите её. Обе сработают со следующего входа, а сейчас просто откройте Wallarium.

После установки в домашний каталог команды лежат в `~/.local/bin`. Если система их не находит, пишите в примерах ниже полный путь,
например `/home/you/.local/bin/wallarium-session`, а в терминале сначала выполните `PATH=~/.local/bin:$PATH`.

### niri

В `~/.config/niri/config.kdl`:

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

Правило для слоя нужно потому, что Hyprland плавно проявляет каждый новый фон: без него при каждой
смене обоев на мгновение проступает собственный фон Hyprland. Hyprland 0.57 читает только
`hyprland.lua`; более старому выпуску, который ещё использует `hyprland.conf`, нужны такие строки
(не проверено):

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

Ещё удалите строку `output * bg ...` из стандартной конфигурации. Она запускает `swaybg`, который закрывает Wallarium после каждого `swaymsg reload`.

### labwc

В `~/.config/labwc/autostart`; так же работают другие рабочие столы на wlroots, у которых есть такой файл:

```sh
wallarium-session start
wallarium-tray --wait-for-host 30 &
```

### KDE Plasma

Один раз выполните в терминале. Первый `printf` добавит в автозапуск Wallarium, второй — значок в трее. До этого проверьте, что
`command -v wallarium-session` печатает путь.

```sh
mkdir -p ~/.config/autostart
printf '[Desktop Entry]\nType=Application\nName=Wallarium\nExec=%s start\nOnlyShowIn=KDE;\n' \
  "$(command -v wallarium-session)" >~/.config/autostart/wallarium-plasma.desktop
printf '[Desktop Entry]\nType=Application\nName=Wallarium tray\nExec=%s --wait-for-host 30\nOnlyShowIn=KDE;\n' \
  "$(command -v wallarium-tray)" >~/.config/autostart/wallarium-tray.desktop
```

Если Wallarium стоит в домашнем каталоге, не добавляйте значок из списка приложений в «Параметрах системы»: там запомнится путь одной версии, а
обновление её удалит.

**Значки рабочего стола.** Plasma рисует свою картинку, значки и виджеты, и обои их закрывают. Чтобы значки были сверху, откройте в Wallarium **Настройки →
Значки рабочего стола в KDE Plasma** и нажмите **Показывать значки поверх обоев**.

- Каждый рабочий стол, на всех мониторах и во всех комнатах, получит тип обоев Plasma **Wallarium**. **Вернуть прежние обои Plasma** отменяет это.
- Чтобы включить так один монитор или комнату, щёлкните их рабочий стол правой кнопкой, откройте «Настроить рабочий стол и обои» и выберите тип там.
  В первый раз это окно закроется само; выбор сохранится.
- Если меню по правому щелчку не открывается, щелчок забирают обои. Тогда выберите тип в **«Параметры системы» → «Обои»**.
- С этим типом обои не реагируют на мышь, а пока Wallarium не работает, рабочий стол чёрный.

### GNOME

GNOME 49, 50 или 51 на Wayland. GNOME не даёт программам рисовать позади окон, поэтому в комплекте Wallarium есть небольшое расширение. Если вы его уже включили, переходите к шагу 3.

1. Один раз выйдите из сеанса и войдите снова: новые расширения GNOME находит только при входе. То же нужно после обновления, которое меняет расширение.
2. Включите его командой `gnome-extensions enable wallarium@wallarium.github.io` или в приложении «Расширения», если оно есть.
3. Один раз выполните в терминале. Первый `printf` добавит в автозапуск Wallarium, второй — значок в трее. До этого проверьте, что
   `command -v wallarium-session` печатает путь.

   ```sh
   mkdir -p ~/.config/autostart
   printf '[Desktop Entry]\nType=Application\nName=Wallarium\nExec=%s start\nOnlyShowIn=GNOME;\n' \
     "$(command -v wallarium-session)" >~/.config/autostart/wallarium-gnome.desktop
   printf '[Desktop Entry]\nType=Application\nName=Wallarium tray\nExec=%s --wait-for-host 30\nOnlyShowIn=GNOME;\n' \
     "$(command -v wallarium-tray)" >~/.config/autostart/wallarium-gnome-tray.desktop
   ```

GNOME показывает значки в трее только с расширением «AppIndicator and KStatusNotifierItem Support». В Ubuntu оно включено сразу.

- **Значки рабочего стола** остаются над обоями. Пока они включены, как в Ubuntu, обои не реагируют на мышь.
- **Без значков** реагируют, но тогда обои, которым нужна мышь, забирают и правый щелчок: меню рабочего стола над ними не открывается.
- **В обзоре и на экране блокировки** виден фон самого GNOME.

Проверено: рабочий стол целиком — в GNOME 50 с одним монитором, в виртуальной машине; само расширение — в 49, 50 и 51 с двумя виртуальными мониторами.

### Cinnamon, MATE, XFCE

Экспериментально, на X11. Пакеты сами запускают Wallarium при входе. После установки в домашний каталог выполните команды из раздела
[KDE Plasma](#kde-plasma), заменив `OnlyShowIn=KDE;` на `OnlyShowIn=X-Cinnamon;XFCE;MATE;`.

## Веб-обои

Им нужен браузер: ещё 120 МБ загрузки пакетом или 340 МБ в домашний каталог. Установщик о нём спрашивает. Чтобы добавить его позже:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --web
```

Если Wallarium стоит в домашнем каталоге, закончите её на `--home --web`. Затем перезапустите службу: `systemctl --user restart wallarium.service`. У пакетов
`--no-web` убирает браузер.

Пакет `cef` вашего дистрибутива — другой версии и не подойдёт. Как взять браузер из другой папки, написано в
[установке вручную](install-manual.md#браузер-в-своей-папке).

Ещё веб-обоям нужен дистрибутив, где `/bin`, `/lib`, `/lib64` и `/sbin` — ссылки внутрь `/usr`. Почти все нынешние так и устроены.

### Веб-обои в Ubuntu

Этот шаг нужен, только если Wallarium стоит в домашнем каталоге. С пакетами делать ничего не надо.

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

## Обновление

**Пакеты** приходят с обновлениями системы: `apt upgrade`, `dnf upgrade`, `pacman -Syu` или центр приложений. Служба обоев перезапускается сама,
поэтому обои на мгновение пропадают. Открытое окно и значок в трее остаются прежней версии, пока вы не войдёте в сеанс снова.

**В домашнем каталоге** выполните [команду](#одна-команда) ещё раз, а если для вашей системы есть и пакеты — с `--home`. Предыдущая версия останется рядом с новой.

Ваши настройки, `~/.config/wallarium/config.toml`, сохраняются. Если изменился формат того, что служба помнит для себя, этот файл откладывается
как `<name>.old-v<N>`. Библиотеку Steam Wallarium никогда не трогает.

<details>
<summary><b>В Arch: «signature from … is invalid»</b></summary>

В Arch вскоре после выхода новой версии Wallarium `pacman -Syu` может остановиться с сообщением
`wallarium: signature from … is invalid`. База и её подпись — два файла, и GitHub разрешает кэшам хранить каждый
из них до десяти минут (`max-age=600`), поэтому в это время старый файл может прийти вместе с новым. Тогда
pacman останавливает **всё** обновление, а не только Wallarium, и ничего не меняет. Повторите через несколько
минут. Если ждать нельзя, на время обновления поставьте `#` перед строкой
`Include = /etc/pacman.d/wallarium.conf` в `/etc/pacman.conf`.

</details>

### Переход с 0.1.0

1. Один раз выполните [команду](#одна-команда). Она заменит архив или пакеты 0.1.0; пакет,
   [собранный по рецепту](install-manual.md#arch-linux-сборка-по-рецепту), иногда нужно сначала удалить. С этого дня система знает о новых версиях.
2. Выйдите из сеанса и войдите снова. В GNOME так подхватится и новое расширение.
3. Заново выберите обои и настройки, это нужно один раз. Некоторые из тех, что 0.1.0 отклоняла, например DOOM Visualizer, теперь работают. Теперь они лежат в [одном файле](configuration.md#файл-настроек), и обновления его сохраняют.
4. Если Wallarium у вас уже запускается при входе, ничего не меняйте: прежний путь и прежняя `wallarium-session session` работают. Если нет,
   [добавьте его сейчас](#запуск-вместе-с-сеансом): Wallarium завершается вместе с сеансом.

У одних и тех же обоев на двух мониторах теперь одна скорость и одна реакция на мышь. Их собственные свойства, например цвета, различаться могут.

## Удаление

1. Если в KDE Plasma вы включали значки поверх обоев, нажмите в настройках Wallarium **Вернуть прежние обои Plasma**.
2. Выполните:

   ```sh
   curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --remove
   ```

3. Уберите добавленные строки автозапуска; в Plasma и GNOME — `rm ~/.config/autostart/wallarium-*.desktop`.

Настройки и выбранные обои останутся. Чтобы удалить и их, сотрите `~/.config/wallarium`, `~/.cache/wallarium`,
`~/.local/share/wallarium` и `~/.local/state/wallarium`.

Как обойтись без скрипта, написано в разделе [«Удаление вручную»](install-manual.md#удаление-вручную).

## Подключение репозитория вручную

Всё это за вас делает [одна команда](#одна-команда). Пакет `wallarium-repository` добавляет адрес репозитория и ключ, которым тот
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

**Arch, CachyOS и другие с pacman 6.1 или новее:** третья команда добавит в `/etc/pacman.conf` строку
`Include = /etc/pacman.d/wallarium.conf`:

```sh
curl -fLO https://wallarium.github.io/wallarium/wallarium-repository.pkg.tar.zst
sudo pacman -U ./wallarium-repository.pkg.tar.zst
sudo /usr/share/libalpm/scripts/wallarium-repository add
sudo pacman -Syu wallarium wallarium-web
```

База репозитория подписана, в ней лежит подпись каждого пакета, и pacman проверяет обе.

Файл источника (`/etc/apt/sources.list.d/wallarium.sources`, `/etc/yum.repos.d/wallarium.repo` или
`/etc/pacman.d/wallarium.conf`) можно менять: обновления оставят ваш вариант и ни о чём не спросят, а если
сменится адрес, положат новый файл рядом: `wallarium.sources.dpkg-dist`, `wallarium.repo.rpmnew` или
`wallarium.conf.pacnew`. Если обновления Wallarium перестали приходить, поищите новый адрес там. Чтобы убрать
репозиторий, удалите пакет `wallarium-repository`, а не этот файл.

`wallarium-web` нужен для веб-обоев; если они не нужны, не ставьте его. Он приносит браузер,
подходящий установленной версии, — и тогда, когда следующей версии понадобится другой.

Файлы deb и rpm лежат и на [странице выпусков](https://github.com/wallarium/wallarium/releases/latest).
Поставленные оттуда, они сами не обновляются.

## Что делают пакеты

Всё ставится в `/usr`: основная и вспомогательные программы — в `/usr/lib/wallarium`, команды `wallarium`,
`wallarium-picker`, `wallarium-tray` и `wallarium-session` — в `/usr/bin`, пользовательский юнит systemd
`wallarium.service` (не включён), пункты меню для окна и трея, расширение GNOME Shell и тип обоев для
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
  разрешает движку запускать песочницу браузера. Шаг, [описанный выше](#веб-обои-в-ubuntu), не нужен,
  а собственные правила Ubuntu для bubblewrap остаются как есть.
- **Fedora:** пакет ставит `ffmpeg-free`: он показывает H.264 через пакет Fedora `openh264`, но не HEVC.
  Для HEVC замените его полным FFmpeg из RPM Fusion:

  ```sh
  sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
  sudo dnf swap ffmpeg-free ffmpeg --allowerasing
  ```
