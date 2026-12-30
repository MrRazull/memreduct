# Mem Reduct Rust

[**Скачать для Windows**](https://github.com/MrRazull/memreduct/releases/latest) · [English](#english) · [История версий](CHANGELOG.md) · [Сборка](RELEASING.md)

Лёгкая утилита для наблюдения за оперативной памятью и ручной очистки в Windows. Показывает доступную память, использование файла подкачки, системный кэш и запас до лимита выделенной памяти. Программа работает в трее. Интернет для её работы не требуется.

Это самостоятельная версия на Rust на основе [Mem Reduct от Henry++](https://github.com/henrypp/memreduct). Релизы этого репозитория выпускает команда форка.

## Установка

На [странице выпуска](https://github.com/MrRazull/memreduct/releases/latest) выберите формат и процессор. Тип системы указан в **Параметры → Система → О системе**. Для большинства компьютеров Intel и AMD подходит x64. Для Windows на Snapdragon выбирайте ARM64.

| Формат | Как запустить | Как обновить |
|---|---|---|
| Установщик · `setup.msi` | Откройте MSI, нажмите **Install**, затем найдите **Mem Reduct Rust** в «Пуске». | Завершите программу через трей и откройте новый MSI той же архитектуры. Выберите **Update**. Настройки сохранятся. |
| Portable · `portable.zip` | Распакуйте архив целиком в папку с правом записи и откройте `app\memreduct-rs-gui.exe`. | Завершите программу. Сохраните резервную копию. Распакуйте новую версию в другую папку. Для переноса настроек скопируйте только `app\memreduct-rs-preview.ini`. |

**Цифровой подписи пока нет.** Windows может показать предупреждение. Используйте файлы из этого репозитория. Сверьте SHA-256 с `SHA256SUMS.txt` в том же выпуске. Контрольная сумма позволяет проверить целостность скачанного файла. Издателя она не удостоверяет. Не отключайте защиту Windows.

- Интерфейс по-русски включается через **F2 → General → Select language → Русский → Apply**.
- Закрытие окна сворачивает программу в трей. Для полного выхода выберите **Выйти** в меню значка.
- Кнопка **Очистить память** сразу запускает очистку. Для просмотра списка операций щёлкните по ней правой кнопкой. Windows может запросить права администратора. Некоторые операции потребуют дополнительного подтверждения.
- Очистка может вызвать повторное чтение данных с диска и замедлить другие программы. Если памяти достаточно, дополнительная очистка обычно не нужна.
- Журнал диагностики включается в настройках. Автоочистка требует запуска GUI с правами администратора, с ключом `--enable-preview-auto` и с включённым правилом. Обновления программы устанавливаются вручную.

## Профили и удаление

MSI устанавливает программу для текущего пользователя в `%LOCALAPPDATA%\Mem Reduct Rust x64` или `%LOCALAPPDATA%\Mem Reduct Rust ARM64`. Удалите её через **Параметры → Приложения → Установленные приложения**. Пользовательские настройки и журналы сохраняются. У portable достаточно закрыть программу и убрать распакованную папку, предварительно сохранив нужные данные.

В обоих вариантах оставьте рядом с EXE исходный `portable.dat`. Он выбирает локальный профиль для GUI и CLI. В имени `memreduct-rs-preview.ini` сохранена совместимость с тестовыми сборками. Перед переходом с Preview завершите её через трей. Старая C-версия и Preview имеют отдельные установки. Автоматического переноса их профилей нет.

## English

[Download Mem Reduct Rust for Windows](https://github.com/MrRazull/memreduct/releases/latest). Choose **x64** for Intel or AMD and **ARM64** for Windows on Arm. This is an independent Rust port of [Henry++'s Mem Reduct](https://github.com/henrypp/memreduct).

- **Installer** — open the setup MSI and choose **Install**. Start the app from the Start menu. Exit from the tray before running a newer MSI of the same architecture. The per-user installer keeps your settings during upgrades and removal.
- **Portable** — extract the entire ZIP into a writable folder and run `app\memreduct-rs-gui.exe`. Keep `portable.dat` beside the executables. To migrate settings, copy only `memreduct-rs-preview.ini` from the old app folder after exiting.
- **Security** — the builds are unsigned. Compare the download with the published SHA-256 list. Keep Windows security protections enabled.
- **Usage** — press F2 for Settings. Closing hides the window. Choose **Exit** in the tray to quit. Click the cleanup button to start, or right-click for a read-only plan. Cleanup can require administrator rights and can temporarily slow down other applications.

## CLI

Run these read-only commands in PowerShell from the folder containing the EXEs.

```powershell
.\memreduct-rs.exe --version
.\memreduct-rs.exe --status --json
.\memreduct-rs.exe --clean --dry-run --json
```

The CLI never prompts to elevate. Use `--help` for details. Keep the profile marker with both executables.

## License

[GNU GPL v3](LICENSE). Original Mem Reduct © 2011–2026 Henry++. Rust port and Windows packaging by the contributors to this fork. The release includes the corresponding application and installer sources. See [RELEASING.md](RELEASING.md) to build the binaries and reproduce the installers.
