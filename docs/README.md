# Wallarium

Собственный движок живых обоев на Rust и wgpu. Это самостоятельный продукт,
а не программа, заточенная под Wallpaper Engine из Steam. Движок воспроизводит
проекты Wallpaper Engine (Scene, Video, Web) ради удобства: чтобы пользователю
сразу была доступна большая библиотека существующих обоев и их не приходилось
создавать с нуля. Совместимость с Wallpaper Engine — средство, а не цель продукта.
В будущем возможен собственный формат обоев.

Знания о форматах Wallpaper Engine и интеграции с Linux взяты из
[Almamu/linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine).
Импортированные обои должны выглядеть и вести себя так же, как в оригинальном
Wallpaper Engine на Windows. Архитектура, качество и измеряемая эффективность
при этом должны быть лучше, чем у upstream. Построчный перевод C++ цели не составляет.

Движок показывает обои, которые ему передали явным путём. Выбор, поиск, покупка
и установка обоев — задача отдельного будущего приложения поверх движка
(см. [product.md](product.md#граница-движка-и-приложения)).

Первая платформа — CachyOS с compositor niri (Wayland). Остальные Wayland
compositor, X11, Windows и macOS добавляются позже за той же платформенной
границей.

Этот каталог описывает **целевое состояние**: что продукт должен делать
и как должен себя вести. Здесь нет текущего статуса, истории и деталей реализации.
Как продукт работает на самом деле, показывает код.

## Навигация

- [user/](user/install.md) — пользовательская документация на английском: установка, использование, настройка, поддерживаемые возможности, совместимость, решение проблем.
- [user/ru/](user/ru/install.md) — та же пользовательская документация на русском; общий обзор — [README.ru.md](../README.ru.md).
- [product.md](product.md) — идея и позиционирование, граница движка и приложения, платформы, приоритеты, не-цели и принципы.
- [architecture.md](architecture.md) — компоненты и их ответственность, потоки данных, границы доверия и платформ.
- [glossary.md](glossary.md) — термины предметной области и проекта.
- [behavior/scene.md](behavior/scene.md) — Scene-обои: ресурсы, рендеринг, эффекты, частицы, текст, SceneScript.
- [behavior/video.md](behavior/video.md) — Video-обои: форматы, цвет, время, цикл, декодирование.
- [behavior/web.md](behavior/web.md) — Web-обои: браузер, изоляция, Wallpaper Engine web API, сеть.
- [behavior/application.md](behavior/application.md) — отказ для Application-обоев и поддержка Unity WebGL в Web-обоях.
- [behavior/audio.md](behavior/audio.md) — звук обоев, аудиореактивность, владение звуком, automute.
- [behavior/session.md](behavior/session.md) — запуск, мониторы, Shared, пауза, hotplug, сон, восстановление, автозапуск.
- [behavior/configuration.md](behavior/configuration.md) — CLI, свойства обоев и presets, сохранённые настройки.
- [behavior/control.md](behavior/control.md) — протокол управления manager v2: команды, события, ошибки, гарантии (для CLI и GUI).
- [behavior/app.md](behavior/app.md) — приложение выбора обоев и значок в трее: каталог, мониторы, свойства, настройки показа.
- [../packaging/macos/README.md](../packaging/macos/README.md) — сборка и установка на macOS (Apple Silicon), что там работает и как проверить первый запуск.
