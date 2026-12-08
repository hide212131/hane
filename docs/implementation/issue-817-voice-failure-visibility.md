# Issue #817 実装設計: 音声コンポジションの失敗時の候補保持と理由の可視化

## 背景と目的

whisparrot の Nemotron フェーズ3（エンジンモード接続）により、エンジン側は voice/1 の枠内で次を送るようになった。

- 認識が失敗で終わる録音でも、確定済みの segment.raw は lastSeq まで送出済みで、session.end が failed（overloaded / timeout / recognition_failed）になり得る
- 無音の発話確定ごとに silent の seq が入る（Nemotron では頻度が上がる）
- エンジン側の失敗は sessionId・seq つきで理由コード記録済み（whisparrot 側 diag）

Hane 側で候補の保持・理由の表示・記録をそろえ、連携の失敗可視化（信頼性設計B §3）を完結させる。

## 変更内容

### 1. failed 終了時の候補保持
- session.end の status が failed でも、lastSeq > 0 で受信済みの segment.raw は候補として保持する（一律破棄しない）。
- 保持した候補は従来どおり利用者の操作（Enter 確定 / Esc 破棄）の対象にする。自動で本文へ確定しない。
- candidates_discarded の記録は、実際に破棄したときだけ・理由つきで残す。

### 2. silent の扱い
- status が silent の seq は失敗として数えない（strip の失敗表示、集計の両方）。

### 3. 理由コードの日本語表示
- session.end の code: overloaded（負荷・欠落で打ち切り）、timeout（停止後の回収期限）、recognition_failed（認識の失敗）を voice strip に日本語で表示する。既存の microphone_* / engine_failed の表示と並べて扱う。
- segment.raw / segment.polished の status: failed の未知の code は、汎用の日本語表示（例: 処理に失敗しました）に落とす（将来の細分化コード追加への前提）。

### 4. 録音中表示の更新
- 録音中の表示は最初の segment.raw の到達から更新する（固定区間を待たない）。

### 5. 記録（設計B §3）
- candidate_shown / commit_applied / commit_rejected を sessionId・seq つきで記録する。本文は記録しない。
- IME 保留・世代変更・保留上限を個別の理由で記録する。
- 集計はセッションをまたいで保持し、失敗の傾向が見える形にする（保存先は既存の診断の仕組みに合わせる）。

### 6. 停止待ちの確認
- エンジン側の最大所要は約32.3秒。Hane の停止待ち35秒で収まることをテストまたはコード上の定数で確認し、begin 監視10秒とコールド時の session.start 即達の前提を明記する。

## テスト
- failed 終了（lastSeq > 0）で候補が残り、Enter で確定・Esc で破棄できること
- failed 終了（lastSeq = 0）では候補が無いこと
- silent が失敗に数えられないこと
- 理由コード3種の表示文言と、未知コードの汎用表示
- 記録に sessionId・seq が入り本文が入らないこと
- cargo test は --no-fail-fast で全ターゲットを確認し、各ターゲットの test result 行を全数確認すること
- 設定を切り替える UI テストは StateStores::memory() と EditorView::from_sessions で隔離すること。実 AiService を使うテストは終了前に接続を外すこと

## 範囲外
- 適用ACK（candidate.applied / rejected の Hane→エンジン通知、capability 合意が要る）
- hello への engine 実装名の追加
