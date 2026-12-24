# Командная строка и скрипты

[English](../command-line.md) | Русский

| Я хочу… | |
|---|---|
| поставить обои на паузу, выключить или включить | [Управлять обоями](#управлять-обоями) |
| поставить обои на монитор из скрипта или по сочетанию клавиш | [Поставить обои на монитор](#поставить-обои-на-монитор) |
| изменить частоту кадров, звук или правила экономии | [Изменить настройки](#изменить-настройки) |
| подобрать цвета системы по обоям | [Следить за обоями](#следить-за-обоями) |
| узнать, почему обои отклонены, снять с них кадр | [Рассмотреть одни обои](#рассмотреть-одни-обои) |

Всё здесь действует на ваш работающий Wallarium, кроме раздела [Рассмотреть одни обои](#рассмотреть-одни-обои): те команды его не трогают.
Все параметры перечисляют `wallarium --help`, `wallarium manager --help` и `wallarium-picker --help`.

## Управлять обоями

```sh
wallarium manager status                    # мониторы, обои, состояние, проблемы
wallarium manager pause  --output eDP-1     # пауза на одном мониторе; без --output — на всех
wallarium manager resume --output eDP-1
wallarium manager stop                      # выключить обои; ваш выбор сохранится
wallarium manager start                     # включить их снова
wallarium manager recover                   # попробовать ещё раз там, где Wallarium сдался
```

`status` печатает JSON и называет мониторы, например `eDP-1` или `DP-1`. `--output` можно повторять.

Если Wallarium не работает, команда скажет об этом и назовёт команду запуска. Чтобы обратиться не к службе своего сеанса, а к другой,
укажите её каталог состояния в `--state-dir` или её сокет в `WLR_CONTROL_SOCKET`.

## Поставить обои на монитор

Без окна, для скриптов:

```sh
wallarium-picker --list                                  # ваша библиотека в JSON
wallarium-picker --put /путь/к/обоям --output DP-1       # или --all-monitors
```

`--list` даёт для каждых обоев папку, которую ждёт `--put`, название, теги и превью. `--put` ждёт, пока обои появятся или не смогут, и
печатает итог. [Формат обеих команд](control-socket.md#библиотека) описан и останется совместимым.

По названию, для сочетания клавиш. Так откроется окно:

```sh
wallarium-picker --select "Winter Comfy" --apply --all-monitors
```

`wallarium-picker --page catalog`, `monitors` или `settings` открывает окно на нужной странице.

## Изменить настройки

`wallarium manager change` принимает объект JSON и меняет только то, что в нём названо. Ключи — те же, что в
[файле настроек](configuration.md#все-ключи):

```sh
wallarium manager change <<'EOF'
{"monitors": [
   {"outputs": ["DP-1", "DP-2"], "set": {"wallpaper": 2282120494, "fps": 60}},
   {"outputs": ["eDP-1"], "set": {"wallpaper": "aurora", "when_covered": "pause"}}],
 "wallpapers": [
   {"wallpaper": 2282120494, "set": {"volume": 30, "speed": 1.25}},
   {"wallpaper": "aurora", "outputs": ["eDP-1"], "properties": {"schemecolor": "#3366cc"}}],
 "power": {"on_battery": "20 fps"}}
EOF
```

Одна настройка — одна строка:

```sh
echo '{"power": {"on_battery": "pause"}}' | wallarium manager change
```

- `monitors` меняет, что и как показывают названные мониторы.
- `wallpapers` меняет обои везде, где они стоят. Их собственные настройки лежат в `properties`; с `outputs` они меняются только на этих
  мониторах.
- `power`, `sound`, `input` и `performance` — общие для всего компьютера.
- `null` возвращает ключу значение по умолчанию. `"wallpaper": "none"` убирает обои с монитора.
- `--config ФАЙЛ` читает объект из файла.

Изменение принимается целиком или не принимается вовсе. Если что-то не подходит, ничего не меняется, а команда завершается с кодом 1 и
говорит, что исправить. После принятого изменения она печатает новое состояние; сами обои появляются чуть позже. Если названных обоев на
этом компьютере нет, остаются прежние, а команда сообщает об этом и завершается с кодом 1.

Каждое изменение пишется в файл настроек. Если скрипт меняет обои при каждом переключении рабочего стола, файл тоже меняется каждый раз, и
после перезагрузки вернутся последние.

## Следить за обоями

`wallarium manager watch` печатает, что происходит, по одному объекту JSON в строке, и продолжает работать. С `--pictures` он отдаёт и
картинку каждых обоев примерно через секунду после их появления. Этот скрипт красит по ней всю систему; ему нужны `jq` и `matugen`:

```sh
wallarium manager watch --pictures |
  jq --unbuffered -r 'select(.type == "wallpaper-shown" and .output == "DP-1") | .picture // empty' |
  while IFS= read -r picture; do
    [ "$picture" = "$last" ] || matugen image "$picture"
    last=$picture
  done
```

- Если монитор один, уберите `and .output == "DP-1"`.
- Для pywal замените `matugen image` на `wal -n -i`.
- Запускайте скрипт вместе с сеансом, как и `wallarium-session start`.

Если Wallarium не работает, команда его ждёт, а после перезапуска подключается снова. Та же картинка тогда приходит ещё раз, и скрипт её
пропускает. События описаны на странице [управляющего сокета](control-socket.md#следить-за-службой); программы могут подключаться к нему и
напрямую.

В DankMaterialShell всё это делает за вас [плагин](https://github.com/wallarium/wallarium-dms).

## Рассмотреть одни обои

Эти команды не трогают ваши обои на экране.

```sh
P=~/.local/share/Steam/steamapps/workshop/content/431960/1888636115   # обои
A=~/.local/share/Steam/steamapps/common/wallpaper_engine/assets      # общие файлы Wallpaper Engine
BIN=/usr/lib/wallarium/bin                                            # вспомогательные программы Wallarium
WORKERS="--shader-worker $BIN/wlr-shader-worker --script-worker $BIN/wlr-script-worker"

wallarium inspect "$P" --assets "$A"            # тип, настройки, что поддерживается
wallarium capture "$P" --assets "$A" $WORKERS \
  --output frame.png --time 5 --size 1920x1080  # один кадр картинкой
wallarium preview "$P" --assets "$A" $WORKERS \
  --size 960x540 --duration 10 --fps 30         # десять секунд в окне
```

После установки в домашний каталог вспомогательные программы лежат в `~/.local/opt/wallarium/releases/<выпуск>/bin/`. Эти строки — для bash и
sh; в fish и zsh пишите оба параметра из `WORKERS` целиком.

| Параметр | Значение |
|---|---|
| `--set ИМЯ=ЗНАЧЕНИЕ` | настройка обоев; можно повторять |
| `--preset КАТАЛОГ` | их пресет |
| `--fps 1..240`, `--playback-rate 0.25..4` | частота кадров и скорость |
| `--fit cover`, `contain` или `stretch` | как картинка заполняет экран |
| `--audio-volume 0..100`, `--mute` | звук; по умолчанию выключен |
| `--audio-source default-monitor` | обои слушают то, что играет компьютер |
| `--pointer on` или `off` | мышь |
| `--web-helper $BIN/wlr-cef-helper --web-runtime /путь/к/cef158` | нужны веб-обоям; их предпросмотр длится не больше 20 секунд |
| `--video-hwdec $BIN/wlr-video-hwdec` | в `preview` и `background` декодировать видео на видеокарте |

`wallarium background "$P" --monitor eDP-1 --forever` с теми же параметрами рисует на одном мониторе без службы, пока вы его не остановите. Это
для проверки.
