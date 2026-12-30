tft-rec
Teamfight Tactics の試合を自動で録画する、非公式の Windows アプリです。

■ 始め方
1. zip を「すべて展開」し、できたフォルダーを好きな場所に移します。
   （Program Files のような、書き込みに管理者の許可が要る場所は避けてください）
2. tft-recorder.exe を起動します。窓は開きません。画面右下のタスクトレイ
   （見えないときは「^」の中）にアイコンが出て、次の試合から録画します。
3. 録画の一覧と設定は、トレイのアイコンか tft-player.exe から開きます。
   録画は「ビデオ」の TFT フォルダーに入ります。
4. クリップは、録画を再生して「クリップ」を押し、範囲を選んで作ります。
5. スクリーンショットは、録画の再生中にカメラのボタンか S キーで撮ります。

くわしい説明: https://github.com/Rererr/tft-rec

■ 「Windows によって PC が保護されました」と出たら
署名をしていないアプリなので表示されます。
配布元（https://github.com/Rererr/tft-rec/releases）から入手したことを確かめたうえで、
「詳細情報」→「実行」を選ぶと起動します。
Windows の「スマート アプリ コントロール」が有効な PC では、起動できないことがあります。

■ 必要なもの
- Windows 11
- HEVC（H.265）で録画できる GPU
- 再生できないときは、Microsoft Store の「HEVC ビデオ拡張機能」を確かめてください。
- クリップ作りと、古い録画の圧縮には ffmpeg が要ります。
  ターミナルで: winget install Gyan.FFmpeg
  入れたあとは、tft-recorder.exe と tft-player.exe を起動し直してください。

■ やめるとき
1. 設定で「Windows の起動時に自動で始める」と「スタートメニューに登録する」を切り、
   「保存」を押します。
2. トレイのアイコンから「終了」を選び、録画の一覧の窓も閉じます。
3. このフォルダーと %LOCALAPPDATA%\tft-recorder を消します。
4. 録画も要らなければ、「ビデオ」の TFT フォルダーを消します。

■ 新しい版に更新するとき
トレイのアイコンから「終了」を選び、録画の一覧の窓も閉じてから、新しい zip の中身を
同じフォルダーに上書きします。設定と録画はそのまま残ります。

■ 免責
This project isn't endorsed by Riot Games and doesn't reflect the views or opinions of
Riot Games or anyone officially involved in producing or managing Riot Games properties.
Riot Games, and all associated properties are trademarks or registered trademarks of
Riot Games, Inc.
