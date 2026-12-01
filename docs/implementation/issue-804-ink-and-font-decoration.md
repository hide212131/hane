# Issue #804 設計: 文字の装飾（B1 濡れツヤ／B2 本文フォント任意指定／B3 墨継ぎ濃淡）

- 対象: origin/main `ae91dec5`（このワークツリー）
- 前提資料: 依頼文に書かれた Issue の要点とカウンシルの役割分担。Issue 本文そのものは、この環境の権限で `gh issue view` を実行できず読めていません。原文と食い違う点があれば、U 項目で補正してください。
- ファイルは変更していません。以下はコードを読んで確かめた事実と、それに基づく設計です。

---

## 0. 現状の確認結果（設計の根拠）

| 項目 | 確認した事実 | 場所 |
|---|---|---|
| 乾くインクの色 | `ink_color(base, level, delta_l, dark)` は OKLab の**明度だけ**を動かす。level は 4 が最も濡れていて 0 が乾いた状態。テスト `ink_color_moves_only_lightness` が「明度だけ」を固定している | `crates/ui/src/ink.rs:490`, `:1233` |
| 色の適用順 | 背景（選択 > 現在一致 > 一致 > 帯）を決めた後、文字色は「構文トーン → リンク → 濡れインク（最後）」の順に上書きされる | `crates/ui/src/line.rs:1716-1776` |
| インクの基準色 | `segment_ink_color` は検索一致と IME 未確定を除外する。基準色はリンク > 構文トーン > Muted（引用）> foreground の順に選ぶ | `line.rs:1380-1400` |
| 表の経路 | 表のセルにも同じ `segment_ink_color` の経路がある | `line.rs:2077` 付近 |
| 台帳の寿命 | `InkLedger` は表示専用。`frame()` が**乾いた span を捨てる**。owner（セッション・世代・ワークスペース）が変わるか履歴を読めないと全消去する。上限は `MAX_SPANS=512`。再起動やタブ切り替えで消える | `ink.rs:139-159, 337-345` |
| 起床 | タイマーは level の変化（5 秒グリッド）と帯の段階でしか起きない | `ink.rs:375-408`, `drying_ink.rs:295` |
| 本文フォント | **本文フォントを指定するコードはない**。`WindowShaper::new` は `window.text_style()` をそのまま使うので、GPUI 既定の `".SystemUIFont"` になる。描画側の行 div も family を指定していない（`ui-monospace` の上書きだけ） | `shape.rs:27-33`, gpui-pre 0.3.6 `style.rs:490`, `line.rs:940,1748,2061` |
| 計測と描画の一致 | 折り返し・x 座標・ヒットテストは `WindowShaper::runs` で計測し、描画は div の文字スタイルで行う。両者が同じフォントを使うことで一致を保っている。`font_revision()` は `style.font()`（family・fallbacks・weight を含む）と zoom のハッシュで、変わるとレイアウトキャッシュを捨てる | `shape.rs:41-46`, `render.rs:138-148` |
| WindowShaper の生成箇所 | `view.rs` に 6 か所、`render.rs`、`link_hover.rs`、`a11y_links.rs`、`basic_editing_keys.rs`、`task_checkbox.rs`、`reading_mode.rs` | grep 結果 |
| 存在しないフォント名 | `TextSystem::resolve_font` は失敗すると**固定スタック**（`.ZedMono`, `.ZedSans`, `Helvetica`, `Segoe UI`, … `Arial`）へ落ちる。システム UI フォントには戻らない | gpui-pre `text_system.rs:255-267, 370-388` |
| 字単位のフォールバック | `Font.fallbacks: Option<FontFallbacks>` の扱い: macOS は利用者指定のリストの後に OS のカスケードリストを付ける。Windows は利用者指定のリストの後に `GetSystemFontFallback` を付ける。Linux は未実装（TODO） | `vendor/gpui-pre-macos/src/open_type.rs:34-170`, `vendor/gpui-pre-windows/src/direct_write.rs:388-441` |
| フォント追加 | `TextSystem::add_fonts(Vec<Cow<[u8]>>)` は font id キャッシュを消して `font_generation` を進める。`all_font_names()` は追加したフォントも含む | gpui-pre `text_system.rs:284-301` |
| 色だけの run | `shape_line` は同じ font_id の run を結合する。`StyledText::with_highlights` は継承スタイルに対して配置時に遅延解決する。したがって**色だけが違う run は字形の配置を変えない** | gpui-pre `text_system.rs:798,912`, `elements/text.rs:433-451` |
| マスク | `Window::with_content_mask` は**矩形**だけ（`overflow_hidden` の div も同じ）。字形でマスクする API はない | gpui-pre `window.rs:3989` |
| 設定の保存 | `settings.conf` の `key=value` 形式。パスは `escape_line` / `unescape_line` で保存する | `crates/session/src/store.rs:651-769` |
| 設定画面 | 「表示」セクションにカード（テーマ／質感／プレーン表示／乾くインク）が並ぶ。子の設定は親スイッチが off のとき disabled + opacity 0.5。文字入力は gpui-component の `InputState`（network_settings などで使用済み） | `settings_screen.rs:643-933` |
| テーマ色 | ライト: fg `0x262626`, 引用 `0x6b6259`, リンク `0x2867a9`, 背景 `0xfaf9f7`。ダーク: fg `0xe8e5df`, 引用 `0xaaa39a`, リンク `0x79b8ff`, 背景 `0x1f2022` | `theme.rs:67-121` |
| 誤字表示 | ui crate には現在ない（grep で該当なし） | — |

---

## 1. 共通の前提と不変条件

- **I-1 表示専用**: B1〜B3 は文書・選択・IME・履歴・dirty に書き込みません。B1 と B3 は**レイアウトに影響しません**（色だけを変える）。B2 はレイアウトを変えますが、計測（`WindowShaper`）と描画（div の文字スタイル）が必ず同じ `Font` を使います。
- **I-2 意味のある色を優先**: リンク（ホバー含む）、構文トーン、検索一致・現在一致、IME 未確定、選択には B1/B3 を掛けません。将来の誤字表示も同じ除外枠に入れます。
- **I-3 静止**: 新しいタイマーやアニメーションフレームを追加しません。B1 は既存の level 変化だけで変わり、B3 はテキストだけで決まる決定的な関数です。
- **I-4 コントラスト**: 最悪の下地（質感の最暗／最明画素＋染み＋帯）で、対象トークンのコントラストが 4.5 以上。
- **I-5 合成順序（文字色）**:
  1. 基準色（リンク > 構文トーン > 引用 > foreground。既存の順）
  2. 濡れている（level ≥ 1）なら `ink_color`（明度）→ B1 ツヤ（色相・彩度。対象色のみ）
  3. 乾いている（level 0）なら B3 濃淡（対象色のみ）
  4. 検索一致・IME 未確定は 1 の色のまま

  実装では `line.rs` に `segment_text_color(segment, level, flow, display, theme, params) -> Option<u32>` を一つ作り、通常行と表セルの両方からこれだけを呼びます。

---

## 2. B1 濡れツヤ

### 2.1 入れる場所

`ink_color` の**中には入れません**。理由は二つです。
- `ink_color` はリンクや構文トーンにも掛かる。
- 「明度だけ」という契約がテストで固定されている（`ink.rs:1233`）。

`ink_color` の後段に別関数を置きます。

```rust
// color.rs
pub(crate) fn shift_ab(rgb: u32, da: f64, db: f64) -> u32 {
    let [l, a, b] = to_oklab(rgb);
    from_oklab(l, a + da, b + db) // 明度は保つ。色域外なら彩度だけ縮む（既存の from_oklab）
}

// ink.rs
/// 寒色方向（OKLab の色相 250°）
const GLOSS_HUE_DEG: f64 = 250.0;
pub(crate) fn gloss_color(color: u32, level: u8, chroma: f32) -> u32 {
    let k = match level { 4 => 1.0, 3 => 0.5, _ => 0.0 };
    if k == 0.0 || chroma <= 0.0 { return color; }
    let c = f64::from(chroma) * k;
    let h = GLOSS_HUE_DEG.to_radians();
    shift_ab(color, c * h.cos(), c * h.sin())
}
```

- `InkParams` に `gloss_chroma: f32` を足します。設定が off なら 0。
- `segment_text_color` では、基準色が `theme.foreground` または `theme.quote_foreground` のときだけ `gloss_color(ink_color(..), level, params.gloss_chroma)` を使います。リンクと構文トーンには掛けません（I-2）。
- 本文色はほぼ無彩色なので、(a, b) に寒色方向のベクトルを足すことは「彩度 +c・寒色寄り」と同じです。ダークの fg `0xe8e5df` はわずかに暖色なので、足すと中立寄りになります（意図どおり）。

### 2.2 段階ごとの値

前提として、依頼文の「段階 0」を ledger の level 4（確定直後）、「段階 2」を level 2 と読み替えています（U-1）。

| 強さ（`drying_ink_strength`） | level 4（段階0） | level 3（段階1） | level 2〜0 |
|---|---|---|---|
| 弱 | +0.010 | +0.005 | 0 |
| 標準 | +0.015 | +0.0075 | 0 |
| 強 | +0.020 | +0.010 | 0 |

- 明度は既存の `ink_color` のずらしに任せます（B1 では動かしません）。
- `DryingInkStrength::gloss_chroma()` を `store.rs` に追加し、`drying_ink_tuning_values_match_the_specification` と同じ形のテストで値を固定します。

### 2.3 設定

- 推奨: **独立キー `drying_ink_gloss`**（bool、既定 true、欠落・不正値は true）。
  - 乾くインクのカードに、帯・染みと同じ並びでチェックボックスを置きます。ラベル案は「確定した文字に、乾くまで濡れたツヤを少し残す」。親スイッチが off なら disabled にします。
  - 強さは既存の「濃さ」に連動させます（新しいボタンは作りません）。
- 帯と染みが独立キーなので、それに揃えました。オーナーが単独で on/off を比べられる利点もあります。キーを足さずに乾くインク本体へ相乗りする案は U-2 に置きます。

### 2.4 行上端帯のハイライト（試作。必須ではない）

コードから分かる範囲での判断です。
- GPUI の content mask は**矩形のみ**です。「字形の上部だけ」を光らせるには、同じ segments をもう一度描き、それを高さ `row.height × k` の `overflow_hidden` の div で切る方法しかありません。
- hane の行は div のツリーなので、この方法自体は組めます。

試作で確認すること:
1. 重ねたコピーと元の字形がピクセル単位で一致するか。重ねる色を元の色と同じにしたスクリーンショットの差分が 0 であること。
2. 字形の縁でアンチエイリアスが二重になり太って見えないか。
3. 選択・キャレット・IME 下線・ヒットテストを複製しないこと。重ねる div にイベントを付けない。
4. 描画コスト。濡れた行だけに限定し、`MAX_SOAK_PATCHES` と同じ考え方で上限を設ける。
5. 縮小モーション設定のときに出さないか。

**推奨: 本 Issue では実装せず、B1 本体の評価後に試作するかを決めます**（U-3）。

### 2.5 受入条件（B1）

- level 4/3 でのみ (a, b) が表の量だけ寒色方向へ動き、明度の差が 0.005 以下。
- level ≤ 2、乾燥時、設定 off では `ink_color` の結果と完全に一致する。
- リンク・構文トーン・検索一致・IME 未確定の色は B1 を on にしても off と同じ。
- 新しい起床・通知が増えない。
- レイアウト・キャレット・文書状態が on/off で同じ（§5）。

---

## 3. B2 本文フォントの任意指定

### 3.1 データと設定キー

```rust
// hane_session::Settings
/// "" = システム標準。保存時は escape_line を使う
pub body_font_family: String,
// （U-5 を採るなら）pub body_font_weight: BodyFontWeight, // Regular | SemiBold
```

- 保存形式は `body_font_family=<escape_line(文字列)>`。欠落・空文字はシステム標準です。
- 利用者が入力した文字列を**そのまま**保存します（候補からの選択も、同じ文字列キーに正式名を書くだけ）。つまり「フォント名の文字列＋候補の提示」を併用し、保存形式は文字列一本です。

### 3.2 解決（hane 側で行い、GPUI の黙ったフォールバックに任せない）

```rust
// crates/ui/src/body_font.rs（新規）
pub(crate) struct BodyFont { font: gpui::Font, status: BodyFontStatus, epoch: u64 }
pub(crate) enum BodyFontStatus { SystemDefault, Found(SharedString), Missing(String) }

pub(crate) fn resolve_body_font(requested: &str, installed: &[String], epoch: u64) -> BodyFont
```

- 空文字なら `".SystemUIFont"`（現状と同じ）。
- 照合は大文字小文字を区別せず、別名表 `BODY_FONT_ALIASES` を通します。例: 「クレー」→`Klee`、「UD デジタル 教科書体」→`UD Digi Kyokasho N-R`。`installed` の正式名に一致したら `Found` です。
  - 別名表の正式な family 名は、実機（macOS / Windows）の `all_font_names()` で確かめてから固定します。推測で埋めず、GUI 検証の確認項目にします。
- 一致しなければ **`Missing` として `".SystemUIFont"` を使います**。GPUI に渡すと Helvetica 系へ落ちるためです（§0）。
- `fallbacks`: hane が持つ定数 `KAISHO_FALLBACKS = ["Klee One", "Klee", "UD Digi Kyokasho N-R"]`（実在する名前だけに絞る）を `FontFallbacks` に入れます。
  - macOS と Windows はこのリストの後に OS のカスケードを自動で付けるので、hane が定義するのは「楷書候補の順」までです。絵文字や記号などの残りは OS に任せます。
  - Linux は GPUI が fallbacks を使わないので、cosmic-text 自身のフォールバックに任せます。対象外の差として記録します。
  - 利用者がゴシック系などを指定した場合も、同じリストを付けるかどうかは U-4 です。推奨は**楷書候補のどれかを選んだときだけ付ける**こと。
- `installed` は `cx.text_system().all_font_names()` の結果です。
  - 起動時は、`body_font_family` が空でないときだけ同期で 1 回取得します（要計測。macOS では CTFontManager の一覧取得）。
  - 設定画面を開いたときは background で取り直し、`EditorView.font_catalog: Option<Arc<Vec<String>>>` に保持します。

### 3.3 適用点（計測と描画を一つの値から作る）

1. `WindowShaper::new(window, zoom)` を `WindowShaper::new(window, zoom, &BodyFont)` に変え、`style.font_family / font_fallbacks / font_weight` を `BodyFont.font` で上書きします。
   - **引数を増やすことで、全 13 か所の呼び出しがコンパイルエラーになり、取りこぼしを防げます。**
   - 呼び出しは `EditorView::body_shaper(window)` に集約します。
2. `font_revision()` のハッシュに `BodyFont.epoch` を加えます。
   - `add_fonts` の後は family 名が同じままでも実際の字形が変わり、既存のハッシュでは検出できないためです。
3. 描画側は `render.rs:512` の `"editor-body"` div に `.font(body_font.font.clone())` を付け、全行が継承するようにします（styled.rs の `font()` は fallbacks も設定します）。
   - `ui-monospace` の上書き（コードブロック・インラインコード）は今のまま子で勝ちます。
   - 読みモードが別の木で描かれていないかを確かめ、同じ値を渡します（テストで固定。§5）。
4. 太字・セミボールドは今の `runs()` と `styled_block` のとおり weight だけを差し替えます。family は BodyFont を継承します。

### 3.4 ウェイト

- **既定は両テーマとも Regular（400）。テーマによる自動切り替えはしません。**
  - 理由1: テーマを切り替えるたびに再レイアウトが起きる。
  - 理由2: Klee One は 400/600 の 2 ウェイトしかない。本文を 600 にすると、太字（700→600 に丸まる）と見分けがつかなくなる。
- ダークで細線が見えにくくならないかは GUI 検証で確かめます（ダーク・zoom 100%・Klee One／クレー／教科書体の 3 種）。
- 不足なら U-5 の「本文をやや太く（SemiBold）」を**テーマ共通**の選択として足します。2 ウェイトのフォントでは太字と区別できなくなることを設定の注記に書きます。
- UD デジタル 教科書体は R と B が別 family です。N-R を指定したときの太字が macOS で合成されない点、Windows では DirectWrite の合成に頼る点も確認項目に入れます。

### 3.5 設定画面（ボタンを最小限に）

「表示」セクションに「本文フォント」カードを 1 枚足します。

- **入力欄 1 つ**（gpui-component `InputState`）。プレースホルダは「システム標準」。空欄にすれば標準に戻るので、リセットボタンは置きません。
- 入力欄の下に**候補の行**（最大 6 件。ボタンではなく、クリックできる文字の行）:
  - 空欄のとき: 楷書の候補を表示します。インストール済みは選択でき、未インストールは薄字で入手方法の一言（例: macOS「Font Book からクレーを入手」、Windows「UD デジタル 教科書体は標準搭載」、Klee One「無償・OFL」）を添えます。
  - 入力中: `font_catalog` を部分一致で絞ったものを表示します。
- **適用のタイミング**: 候補をクリックしたとき、または入力が既存の family と完全に一致した状態で Enter を押すかフォーカスを外したとき。打鍵ごとには適用しません（途中の名前で再レイアウトが走るのを防ぐ）。
- **状態の 1 行**: 「使用中: Klee One」／「『xxx』が見つからないため、システム標準で表示しています」。
- 見本の 1 行（例:「永 あいう Aa 123」を選んだフォントで表示）は任意です。

### 3.6 Klee One の同梱

- **推奨: 第一段階では同梱しません**（U-6）。macOS のクレーと Windows の UD 教科書体で楷書の希望は満たせます。容量（実ファイルで確認が必要。CJK で 2 ウェイトなら数 MB 級以上）と、ライセンス表示の運用を後回しにできます。
- 同梱する場合の経路:
  - アプリのリソースに `KleeOne-Regular.ttf` / `-SemiBold.ttf` と `OFL.txt` を置きます。`include_bytes!` は使いません（バイナリが太るため）。
  - `body_font_family` が Klee One を指したとき、または候補で「Klee One（同梱）」を選んだときだけ読み込み、`cx.text_system().add_fonts(vec![Cow::Owned(bytes)])` を呼んで `BodyFont.epoch += 1` します。
  - 配布物の第三者ライセンス一覧に OFL を載せます。Reserved Font Name の有無を確かめ、ある場合はサブセット化（＝改変）をしません。

### 3.7 受入条件（B2）

- 指定がないときは、現在と同じ `.SystemUIFont` で、レイアウトも同じ（回帰なし）。
- インストール済みの名前を指定すると、本文（見出し・リスト・引用・表を含む）がそのフォントで描かれる。コードは `ui-monospace` のまま。
- キャレットの x と `offset_for_x` の往復が、指定したフォントでも一致する。
- 存在しない名前ではシステム標準で表示し、設定画面に「見つからない」と出す。Helvetica 系には落ちない。
- フォントを変えても文書の revision・dirty・undo・選択は変わらない。
- 再起動後も設定が保たれる。

---

## 4. B3 墨継ぎの濃淡

### 4.1 割り当て方式: 局所ハッシュを推奨し、台帳方式は採らない

台帳方式を採らない理由（コードから確認）:
- `InkLedger` は乾いた span を `frame()` で捨てる。
- owner が変わる、履歴が切れる、上限 512 を超える、再起動する、のどれでも消える。
- ファイルから開いた文やペーストした文には割り当てがない。

濃淡が出るのは「乾いた後」なので、台帳方式にすると乾いた範囲を持ち続ける恒久的な状態（実質的に文書の付帯状態）を新しく作ることになり、I-1 とタブ切り替え後の安定性に反します。

参考として、台帳方式にする場合の最小の拡張を書いておきます。`InkLedger` に `flow: Vec<(SourceRange, u32 seed)>` を足し、`apply_delta` で `rebase_range` に通し、`frame` の retain では捨てず、上限を別に設けます。ただし開いた文書全体は覆えません。

### 4.2 局所ハッシュの式

- **単位**: source の行（`line.source_range` の文書テキスト）の書記素。visual text は使いません。キャレットが入ると記法が開示されて visual text が変わり、濃淡がずれるためです。source なら開示状態やプレーン表示の切り替えで変わりません。描画するときに `layout.visual_range_on_row` で行の visual 座標へ写像します（`row_ink_visuals` と同じ。隠れた記法の上の値は捨てます）。
- **墨継ぎ点（リセット）**: 書記素 k が次のいずれかなら距離 d=0 とします。
  - 行頭（改行の後）
  - 直前の書記素が `。！？` のどれか（`、` ではリセットしない）
  - `d ≥ 10` かつ `h(g[k-1], g[k], SEED_DIP) % 11 == 0`（期待される周期は約 20 字）
  - `d ≥ 30`（上限）
- **かすれ量**: `fade = A · min(d, 29)/29 ^ 1.3`。`A = 0.025`。墨継ぎ直後が最も濃く、だんだん薄くなります。
- **一字の揺らぎ**: `j = J · (2u − 1)`。`u = unit(h(g[k-1], g[k], SEED_JITTER))`、`J = 0.008`。
- **合計**: `ΔL = clamp(fade + j, 0, A + J)` を 0.002 刻みに量子化します。
- **方向**: 背景側（ライトでは明るく、ダークでは暗く）。依頼文の「下げる方向」を「濃さを下げる」と解釈しています（U-7）。
- **ハッシュ**: `paper_texture.rs` の splitmix `mix()` を `color.rs`（または `hash.rs`）へ移して共用します。入力は書記素の UTF-8 バイトに FNV-1a を掛けたものと seed です。`DefaultHasher` はバージョン間の安定性が保証されていないので使いません。
- **安定性の根拠**:
  - 値は前後の書記素と、直近の墨継ぎ点からの距離だけで決まり、文書上の絶対位置を使いません。
  - 編集の影響は、編集点から**次の墨継ぎ点まで（最大 30 書記素、かつ文末まで）**に限られます。
  - 他の行や他の文の編集では変わりません（§5 のプロパティテストで固定）。

### 4.3 対象と描画

- **対象**: 基準色が `foreground` または `quote_foreground` で、乾いていて（level 0）、検索一致・IME 未確定・monospace でない区間。リンクと構文トーンは除きます。
- **描画**: segment の分割は**増やしません**（`ink_split_edges` はそのまま）。各 segment の `.child(String)` を `StyledText::new(text).with_highlights(flow_runs)` に替え、色だけの `HighlightStyle` を渡します。同じ font の run は結合されて整形されるので、字形の位置は変わりません（§0）。
- **コスト**: 見えている行だけを毎フレーム計算します（書記素の走査と mix）。既存の性能テストで測り、必要なら `(line source hash) → Vec<(Range, ΔL)>` のキャッシュを block_cache と同じ寿命で持ちます。

### 4.4 コントラスト下限

- 最悪の下地を合成します: 質感の画素（ライトは `LIGHT_BUDGET.min`、ダークは `DARK_BUDGET.max`）＋乾いた区間に掛かり得る帯（`soak_alpha(0, 1.0, strength, dark)`）。全強さ × 両テーマで計算します。
- その上で、`foreground` / `quote_foreground` を `A + J = 0.033` だけ背景側へ寄せたときにコントラスト 4.5 以上であることを、既存の `soak_and_band_keep_the_background_and_every_text_color_readable` と同じ道具（`blend`、`channel_luminance`）でテストします。
- **概算での懸念**（手計算。この環境では計算スクリプトを実行できていません）: ライトの引用色 `0x6b6259` はもともと余裕が小さく、0.033 薄くすると 4.5 を割るおそれがあります。
- 対策: トークンごとの上限表 `FLOW_FADE_CAPS[(token, dark)]` を用意します。テストで「4.5 を保つ最大 ΔL（0.001 刻み）」を求めて定数に固定し、実行時は `min(ΔL, cap)` を使います。cap が 0 なら、そのトークンには濃淡を付けません。

### 4.5 乾くインクとの関係と設定

- 濡れている間（level ≥ 1）は B3 を 0 にします（I-5）。level 1→0 の変化は既存の起床で起きるので、新しい起床はありません。
- 設定キーは `ink_flow`（bool）。推奨既定値は **off** です（U-8）。全文に常に掛かる装飾で、好みが分かれるためです。チェックボックスは「表示」に 1 つだけ置き、ラベル案は「文字に墨継ぎの濃淡をつける」。

### 4.6 受入条件（B3）

- 同じテキストに対して、再起動・タブ切り替え・表示モードの切り替え・記法の開示を経ても同じ濃淡になる。
- 他の行・他の文を編集しても変わらない。
- 編集の影響が次の墨継ぎ点までに収まる。
- 濡れている区間には濃淡が出ない。
- 意味のある色が off と完全に同じ。
- 全トークンでコントラスト 4.5 以上。
- レイアウトとキャレットが on/off で同じ。
- 新しい起床がない。

---

## 5. テスト計画（共通の不変条件の固定）

| 不変条件 | テスト |
|---|---|
| レイアウト・キャレット・文書状態（B1/B3） | `drying_ink.rs` の `rendered()` パターンを流用し、B1 on/off と B3 on/off の 4 通りで `(blocks, caret, doc_state, selection)` が等しいことを確かめる |
| segment を分割しない（B3） | `line_segments_with_ink` の結果の範囲が B3 on/off で同一 |
| 計測と描画が同じフォント（B2） | `body_shaper` の `runs()` の `font.family / fallbacks` と、`editor-body` に付ける `Font` が同じ `BodyFont` から作られることを確かめる。`shape.rs` の `plain_heading_caret_x_matches_painted_text` をフォント指定ありでも回す |
| 生成箇所の取りこぼし（B2） | `WindowShaper::new` の引数変更によるコンパイル時の強制に加え、読みモードでも同じ family であることのテスト |
| 存在しない名前（B2） | `resolve_body_font("NoSuchFont", ..)` が `.SystemUIFont` と `Missing` を返す。別名・大文字小文字を照合する。`epoch` が変わると `font_revision` が変わる |
| 設定の保存（B1/B2/B3） | `store.rs` の往復テスト、欠落と不正値の既定値（`drying_ink_gloss`, `body_font_family`（`escape_line` を含む）, `ink_flow`） |
| 意味のある色 | `segment_text_color` の単体テスト: リンク（ホバー含む）・構文トーン・検索一致・IME 未確定では B1/B3 on/off で色が同一 |
| ツヤとリンクの区別 | ツヤの結果の OKLab 彩度が 0.03 以下で、リンク色との OKLab 距離が 0.08 以上（両テーマ・全強さ） |
| ツヤの値 | `gloss_color` の (Δa, Δb) が表どおり（±0.002）で、ΔL の絶対値が 0.005 以下。level ≤ 2 では入力と完全に一致 |
| 静止 | ツヤ on/off で `next_wakeup` の列が同じ（`the_soak_adds_no_wakeups` と同じ形）。B3 on で何も操作せず 30 秒進めても通知数 0（`count_notifications`） |
| B3 の決定性・局所性 | 同じ入力なら同じ出力。XorShift で他の文・他の行をランダムに編集しても、対象文の ΔL 列が不変。文中への挿入の影響が次の墨継ぎ点（≤30）までに収まる |
| B3 の周期と振幅 | 長文コーパスで墨継ぎの間隔がすべて 10〜30、ΔL は 0 以上 0.033 以下、`。！？` と行頭で d=0 |
| コントラスト | §4.4 の合成テスト、`FLOW_FADE_CAPS` の表をテストで固定 |
| GUI（ローカル、Debug ビルド） | B1: 確定直後のツヤが乾くにつれ消える（ライト/ダーク）。B2: 3 つの楷書フォントの表示、ダークの細線、太字の区別、存在しない名前の表示。B3: 乾いた文の濃淡 |

---

## 6. フェーズの依存と実装順序

1. **B1（小）**: `color.rs::shift_ab`、`ink.rs::gloss_color`、`InkParams.gloss_chroma`、`segment_text_color` への集約（B3 の土台になる）、設定キーとチェックボックス。単独の PR にします。
2. **B2（中）**: `body_font.rs`、`WindowShaper` の引数変更、`editor-body` の font、設定とカード。B1 とは独立なので並行して進められますが、別の PR にします。Klee One の同梱は U-6 で決まった場合だけ、別 PR にします。
3. **B3（中）**: B1 で作る `segment_text_color` と StyledText への置き換えに依存します。B2 の後に置くと楷書フォントで評価できるので、この順を推奨します。
4. （任意）B1 の帯ハイライト試作: B1 の GUI 評価の後、U-3 で決めます。

各フェーズの受入条件は §2.5 / §3.7 / §4.6 のとおりです。

---

## 7. 要判断事項

| ID | 論点 | 推奨 |
|---|---|---|
| U-1 | 依頼文の「段階 0〜2」と ledger の level の対応 | 段階0 = level 4、段階1 = level 3、段階2 = level 2（ここで 0 に戻す） |
| U-2 | B1 の設定を独立キーにするか相乗りにするか、既定値 | 独立キー `drying_ink_gloss`・**既定オン**・強さは「濃さ」に連動。代替案はキーを足さずに乾くインク本体へ相乗り |
| U-3 | 行上端帯ハイライト | 本 Issue では実装しない。B1 評価の後に §2.4 の項目で試作するか判断 |
| U-4 | 楷書以外のフォントを指定したときも楷書候補の fallbacks を付けるか | 付けない（楷書候補を選んだときだけ付ける） |
| U-5 | 本文のウェイト選択 | 初期は出さない（Regular 固定）。ダークの GUI 評価で不足なら、テーマ共通の「やや太く」を追加 |
| U-6 | Klee One の同梱 | 第一段階では**同梱しない**（クレー／UD 教科書体を案内）。同梱する場合は遅延 `add_fonts`＋OFL 表記＋RFN の確認 |
| U-7 | B3 の「下げる方向」の解釈 | 「濃さを下げる＝背景側へ寄せる」（ライトは明るく、ダークは暗く） |
| U-8 | B3 を実施するか、既定値 | 実施する、**既定オフ**、表示セクションのチェックボックス 1 つ |
| U-9 | B3 の対象範囲 | 本文と引用（引用は cap 表しだいで実質対象外になり得る）。見出しも foreground なので対象に含めるかは GUI 評価の後に決める |
| U-10 | フォント UI の形式 | 入力欄 1 つ＋候補の行（最大 6）＋状態の 1 行。適用は候補の選択か、完全一致での Enter・フォーカス外れ |

---

### 補足（確認できなかった点）

- Issue #804 の原文と、ライト引用色まわりの数値のコントラスト（§4.4）は、この環境の権限で `gh` と計算スクリプトを実行できず、確かめていません。後者は手計算の概算で、実装時のテストで確定させる設計にしています。
- 各 OS でのフォントの正式な family 名（クレー／UD デジタル 教科書体）、macOS でクレーが追加ダウンロード扱いかどうか、Klee One のファイルサイズと RFN の有無は推測で固定せず、GUI 検証・実ファイルでの確認項目にしています。

---

## 司令塔補足（2026-12-02）

- 本設計の対象コードは `ae91dec5` ですが、実装は Issue #803 のマージ後（main `729b191a`）を起点とします。行番号は目安として扱ってください。
- 要判断事項 U-1〜U-10 はすべて推奨どおりで決定済みです（Issue #804 の決定コメント参照）。
- 実装は B1 → B2 → B3 の順に、この PR 内のフェーズとして進めます。各フェーズの受入条件（§2.5／§3.7／§4.6）を満たしてから次へ進みます。
- B2 の別名表（クレー／UD デジタル 教科書体の正式な family 名）は、実機の `all_font_names()` で確認してから固定します。推測で埋めないでください。
