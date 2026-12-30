tft-rec
Teamfight Tactics の試合を自動で録画する、非公式の Windows アプリです。

■ 始め方
1. このフォルダーごと、好きな場所に移します。
   （Program Files のような、書き込みに管理者の許可が要る場所は避けてください）
2. tft-recorder.exe を起動します。タスクトレイに常駐し、次の試合から録画します。
3. 録画の一覧と設定は、トレイのアイコンか tft-player.exe から開きます。

■ 「Windows によって PC が保護されました」と出たら
署名をしていないアプリなので表示されます。
配布元（https://github.com/Rererr/tft-rec/releases）から入手したことを確かめたうえで、
「詳細情報」→「実行」を選ぶと起動します。

■ 必要なもの
- Windows 11
- HEVC（H.265）で録画できる GPU
- クリップ作りと、古い録画の圧縮には ffmpeg が要ります。
  ターミナルで: winget install Gyan.FFmpeg
  入れたあとは、tft-recorder.exe と tft-player.exe を起動し直してください。

■ やめるとき
1. 設定で「Windows の起動時に自動で始める」と「スタートメニューに登録する」を切ります。
2. トレイのアイコンから「終了」を選びます。
3. このフォルダーと %LOCALAPPDATA%\tft-recorder を消します。録画は残ります。

■ 免責
This project isn't endorsed by Riot Games and doesn't reflect the views or opinions of
Riot Games or anyone officially involved in producing or managing Riot Games properties.
Riot Games, and all associated properties are trademarks or registered trademarks of
Riot Games, Inc.
