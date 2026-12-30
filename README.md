# tft-rec

Teamfight Tactics の試合を自動で録画する、Windows 用の非公式アプリです。
試合が始まると録画を始め、終わると 1 試合を 1 本の MP4 に保存します。OBS は使いません。

- **自動録画**: ゲームの画面と音だけを録ります。マイクは任意で足せます。
- **プレイヤー**: ラウンド、オーグメント選択、敗北した戦闘に印が付き、そこへ飛べます。順位も一覧に出ます。
- **クリップ**: 好きな範囲を H.264 の MP4 に切り出します。10 MB 以内に収めることもできます。
- **スクリーンショット**: 再生中の場面を、録画と同じ大きさの PNG で保存します。
- **古い録画の圧縮**: 直近の試合だけ元の画質で残し、それより古いものを小さくします（初期設定では切）。

映像の取り込みから圧縮までを GPU 内で済ませ、ゲームへの負荷を抑えています。アプリ自身は外部と通信しません（画面の表示に使う Microsoft WebView2 は、[診断データを Microsoft へ送ることがあります](https://learn.microsoft.com/ja-jp/microsoft-edge/webview2/concepts/data-privacy)）。

> [!NOTE]
> 作者の PC 1 台（Windows 11、GeForce RTX 5070、2560×1440、日本語のクライアント）でしか動作を確かめていません。
> 動かなかったときは、PC の構成を添えて [Issue](https://github.com/Rererr/tft-rec/issues) で教えてもらえると助かります。

## 必要なもの

| | |
|---|---|
| OS | Windows 11。Windows 10 では、ゲームの音だけを録る機能が使えず、音の無い録画になる見込みです |
| GPU | HEVC（H.265）のハードウェアエンコーダー。古い録画の圧縮は、**NVIDIA の GPU だけ**に対応しています。クリップは、NVIDIA が無ければ CPU で作ります。AMD と Intel では録画を確かめていません |
| 再生 | WebView2 ランタイム（Windows 11 には最初から入っています）と、HEVC を再生できる環境。再生できないときは、Microsoft Store の「HEVC ビデオ拡張機能」を確かめてください。無いと、録画の解析も失敗します |
| ffmpeg | クリップの作成と圧縮に使います。`winget install Gyan.FFmpeg` で入ります。録画と再生だけなら要りません |

コーデックは同梱していません。OS、GPU、利用者が入れた ffmpeg のものを使います。

## 使い方

> **exe の配布は準備中です。** Releases にはまだ何もありません。いま使うには、[開発](#開発)の手順でビルドしてください。

1. [Releases](https://github.com/Rererr/tft-rec/releases) から zip を入手し、好きな場所に展開します。設定と記録を exe の隣に書くので、`Program Files` のような書き込めない場所は避けてください。
2. `tft-recorder.exe` を起動します。タスクトレイに常駐し、次の試合から録画します。

署名をしていないため、初回に「Windows によって PC が保護されました」と出ます。上の Releases から入手したことを確かめてから、「詳細情報」→「実行」を選んでください。
Windows の「スマート アプリ コントロール」が有効な PC では、起動できないことがあります。アプリごとに許可する方法はありません。
zip がこのリポジトリの GitHub Actions で作られたものかどうかは、`gh attestation verify <zip> --repo Rererr/tft-rec` で確かめられます。

録画は「ビデオ」フォルダーの `TFT` に入ります（「ビデオ」が OneDrive の中にあるときは、`%USERPROFILE%\Videos\TFT`）。一覧と設定は、トレイのアイコンか `tft-player.exe` から開きます。
Windows の起動時に自動で始めるかどうかも、設定で選べます。

## うまく動かないとき

- **録画が始まらない**: トレイのアイコンに「!」が出ていれば、マウスを載せると理由が出ます。exe の隣の `tft-recorder.log` にも残ります。何も書かれていなければ、設定の「試合を自動録画」（トレイのメニュー）が切れているか、試合の開始を見つけられていません。ゲームが書くログ（`%LOCALAPPDATA%\TFT\Saved\Logs\TFT.log`）で判定しているため、ゲームの更新で動かなくなることがあります。
- **印や順位が付かない**: 同じくログから読むので、ログが残っていない録画には付きません。まれに、勝った戦闘を敗北と判定することがあります。
- **自分の声が入っていない**: マイクを使えないときは、ゲームの音だけで録画を続けます。設定で通知を切っていなければ通知が出て、理由は `tft-recorder.log` に残ります。
- **録画中に PC が落ちた**: その試合の MP4 は再生できません。

## 共有するときの注意

- 録画、クリップ、スクリーンショット、サムネイルには、ほかのプレイヤーの名前やチャットが映ることがあります。マイクを有効にしていれば、自分の声も入ります。
- `tft-recorder.log` には、Windows のユーザー名を含むフォルダー名が入ることがあります。
- **ゲームの `TFT.log` は、Issue などに貼らないでください。** 認証に使う情報を含む行があります。

## ゲームへの関わり方

- ゲームの窓を Windows の標準機能で録り、ゲームが書くログと試合結果のファイルを読むだけです。
- メモリの読み取り、ゲームへの組み込み、入力の自動化、通信の傍受はしません。
- 試合中に、ゲームの情報や助言を表示しません。出るのは、録画の失敗などを知らせる Windows の通知と、トレイのアイコンだけです。解析は試合が終わってから行います。

Riot Games の審査や承認は受けていません。利用規約上の扱いを保証するものではないので、ご自身の判断で使ってください。

## 更新

トレイのアイコンから「終了」を選び、プレイヤーも閉じてから、新しい zip の中身を同じフォルダーに上書きします。
設定と録画はそのまま残ります。

## 削除

1. 設定で「Windows の起動時に自動で始める」と「スタートメニューに登録する」を切り、「保存」を押します。exe のフォルダーを移したあとなら、一度入れて保存してから切ってください。
2. トレイのアイコンから「終了」を選び、プレイヤーも閉じます。
3. exe を置いたフォルダーと `%LOCALAPPDATA%\tft-recorder` を消します。
4. 録画も要らなければ、保存先（初期設定では「ビデオ」の `TFT`）をフォルダーごと消します。録画のほかに、解析の結果、クリップ、スクリーンショットも入っています。

## 開発

仕組みと内部の仕様は [docs/internals.md](docs/internals.md) にあります。
ビルドには [Rust](https://rustup.rs/)（1.88 以降）と、Visual Studio Build Tools の「C++ によるデスクトップ開発」（Windows SDK を含むもの）が要ります。`cargo build --release` でできる `tft-recorder.exe` と `tft-player.exe` を、同じフォルダーに置いて使います。

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## ライセンス

[MIT](LICENSE) です。ただし `src/player/*.woff2` のフォント（DotGothic16、Ark Pixel Font の部分集合）は SIL Open Font License 1.1 で、MIT の対象外です。許諾文は [DotGothic16-OFL.txt](src/player/DotGothic16-OFL.txt) と [ArkPixel-OFL.txt](src/player/ArkPixel-OFL.txt) にあります。
使っている部品のライセンスは [THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt) にまとめています。Rust の標準ライブラリの分は、配布 zip の `RUST-LIBRARY-LICENSES.html` にあります。exe を再配布するときは、これらのファイルを添えてください。

## 免責

This project isn't endorsed by Riot Games and doesn't reflect the views or opinions of Riot Games or anyone officially involved in producing or managing Riot Games properties. Riot Games, and all associated properties are trademarks or registered trademarks of Riot Games, Inc.
