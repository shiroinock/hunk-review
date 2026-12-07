# hunk-review の設計

[README](../README.md) の要件を、どう作るかの設計。まだ実装はない。この文書の OK が出てから作り始める。

- 作り方は GPUI(Zed の UI フレームワーク)にする。見極めの結果は「1. GPUI で作れるか」にある。
- 画面の部品は、hunk-review の中で作らず、デザイン言語と部品集の [lievre](https://github.com/shiroinock/lievre) の GPUI 版の部品として作る。lievre の GPUI 版は gpui だけの上に作り、gpui-kit(gpui-component)は使わない(「5. 部品の出どころ」)。
- 定義へのジャンプを最初に効かせる言語は、Ruby と TypeScript。

## 0. 決めたこと

設計の途中で上がった問いに、ユーザーが答えたもの。各項目の詳しい理由は本文にある。

| # | 問い | 決めたこと |
|---|---|---|
| 1 | GPUI で進めるか | 進める。版を `=` で固定し、上げるときは手で上げる |
| 2 | lievre の GPUI 版の土台 | gpui だけの上に作る。gpui-kit(gpui-component・gpui-base)は使わない |
| 3 | PR のファイルの差分の表示 | lievre に差分の部品(行・hunk の囲み)を作る。gpui-component の `Diff` は包まない |
| 4 | hunk の単位 | git の既定の `-U3`(前後 3 行の文脈でまとまる単位。GitHub の画面と同じ)。あわせて、ファイルはどの場合も省略せずに全文を出す(下の「全文を出す」) |
| 5 | push のあとの印の引き継ぎ | 消した行と足した行の中身が同じ hunk にだけ引き継ぐ。中身が変わった hunk は「見ていない」に戻す |
| 6 | 言語サーバーの入れ方 | PATH を先に探す。nix のパッケージは、見つからないときの予備として後ろに足す(`--suffix PATH`) |
| 7 | PR の head のコードを言語サーバーに読ませる危うさ | 既定では依存を入れない(`bundle install`・`npm ci` を流さない)。リポジトリごとに「信頼する」を付けたときだけ許す |
| 8 | 差分の見せ方 | 1列(ファイル全体に差分を差し込む)と左右(左に base、右に head)を切り替えられる。どちらでも全文を出し、見た印とコメントは同じに使える(「4. 画面」の「差分の見せ方」) |
| 9 | 見た印の置き場所 | hunk の上に行を差し込まず、hunk の左の溝(行番号のさらに左、hunk の高さいっぱいの細い帯)に出す。帯の上端にチェックボックスとコメントの `+` を置き、縦に流しても上端に貼りつく(sticky)。見た hunk は帯の色でも示す。`@@` の範囲の行は無くし、範囲は読み上げとツールチップだけで出す。1列・左右とも同じ(「4. 画面」の「hunk の溝」) |
| 10 | UI の文言 | 元は英語、日本語は JSON で流し込む。短くする。状態は名前と記号(`ruby-lsp ✓`・`ts-ls off`)、ボタンやラベルは短い語。「UI の文言の決まり」・「文言の機構」 |
| 11 | ライト・ダーク | 既定は OS の外観に従う。設定で paper(明るい)か ink(暗い)に固定できる。外観が変わったら、開いたまま切り替わる。色は lievre の Paper と Ink のトークンをそのまま使い、差分の色も両方で 4.5:1 を守る(「4. 画面」の「外観」) |

### 全文を出す(要件)

ユーザーが改めて強く求めている要件として、ここに書いておく。

- PR のファイルも、PR の外のファイルも、どの場合もファイルの全文を出す。差分の見せ方が1列でも左右でも同じ。hunk の前後だけに切らない、文脈の行をたたまない、大きいファイルでも途中で打ち切らない。
- hunk の単位(`-U3`)は「見た」の印を付ける単位で、表示を切る単位ではない。hunk の外の行も、すべて同じ画面に並べる。
- 中身は手元の git から読む。GitHub の API の差分(大きいと切られる)は使わない。
- 例外として本文を出せないのは、2 進のファイルだけ(`2 進` とだけ出す)。1 行がとても長いファイル(minify したものなど)も全文を出し、色分けを止める。横も見えている桁だけを組む(CodeView の仕事)。
- 大きいファイルでも軽く動くように、描くのは見えている行だけにする(仮想化)。データは全文を持つ。

## 1. GPUI で作れるか

### 見立て

**行ける。ただし版の追従に手間がかかる。** 試し(gpui-kit を使ったもの)で、9000 行の TypeScript のファイルを省略せずに全体で描き、差分の行の色・語の単位の強調・色分け(tree-sitter)・行の横の印まで出せた。nix でのビルドも aarch64-darwin で通った(Xcode の Metal のコンパイラを使わずに)。

gpui-kit を使わないと決めたので、試しで gpui-kit が肩代わりしていたもの(コードの表示、色分け、テーマ)は、lievre の GPUI 版で作る。gpui 自身にある仮想化のリスト・文字の組版・入力の口で足りる見込み(下の表)。危ういのは、gpui が 0.x で、週に1度の版で API が変わること。

### 使う crate と版(2026-11-29 時点)

| crate | 版 | 中身 | 使うか |
|---|---|---|---|
| `gpui`(crates.io) | 0.2.2(2025-10) | Zed の公式の公開 | 使わない。1年更新が無い |
| `gpui-pre` ほか `gpui-pre-*` | 0.3.14(毎週) | Zed の main のある時点の写し(`zed@f126950` など)。gpui-component の作者が毎週公開している | **使う**。`gpui-pre` と `gpui-pre-platform`(`runtime_shaders`・`font-kit`・`wayland`・`x11` の feature を自分で付ける) |
| `gpui-kit` / `gpui-component` / `gpui-base` | 0.11.0(毎週) | 60 以上の部品(エディタ・差分・タブなど) | 使わない(決めたこと #2)。作り方の参考にだけする(Apache-2.0) |
| `gpui-fast` | 0.1.19 | gpui-pre を速くした別の写し | 使わない |

- `gpui-pre = "=0.3.14"` のように `=` で固定し、`Cargo.lock` をコミットする。`gpui-pre-*` の crate は同じ版でそろえる。
- gpui-pre は 818 個ほどの依存を、すべて crates.io から取れる(git の依存が無い)ので、nix では `cargoLock.lockFile` だけで済む。
- gpui-pre が止まったときは、Zed の git の commit を直接指す(`git` の依存。nix では `cargoLock.outputHashes` が要る)。

### どこまで既製で、どこから自前か

| 要るもの | gpui(gpui-pre)にあるもの | 自前で作るもの(どこで) |
|---|---|---|
| コードの表示 | 文字の組版(`StyledText`・`TextRun`)、等幅の字、選択の土台 | 読むだけのコードの表示(行番号の溝・選択・コピー・検索)。lievre の CodeView |
| シンタックスハイライト | なし | `tree-sitter` と `tree-sitter-highlight`、`tree-sitter-ruby`・`tree-sitter-typescript` の文法で、capture ごとの色を付ける。色は lievre のトークン |
| 大きいファイルを省略せずに描く | `uniform_list`・`list`(見えている行だけを描く仮想化) | 行の高さをそろえ、`uniform_list` に全行を渡す。lievre の CodeView |
| 差分の行の強調 | なし | 行の地の色・`+`/`−`・語の単位の強調。語の差は `similar` か `imara-diff` で取る。lievre の DiffLine |
| 行の横の印(hunk の「見た」) | `uniform_list` の `UniformListDecoration`(見えている範囲とスクロール量を毎フレーム受け取って、リストの上に重ねて描く口) | hunk の溝と、そこに貼りつくチェックボックス・`+`。lievre の DiffHunk |
| 読み上げ | AccessKit の口(`.role()`・`.aria_label()`・`.aria_toggled()`) | 溝のチェックボックスの名前(範囲を含む) |
| タブ | なし(`div` と入力の口だけ) | ファイルのタブとグループ。lievre の FileTab |
| LSP のつなぎ込み | なし | LSP のクライアント(hunk-review の core)と、押した位置 → 定義の口(CodeView のイベント) |
| 日本語入力(コメントの段) | `EntityInputHandler`(IME の口) | 文を書く欄。lievre の Textarea |

gpui-kit の部品(試しで使った `Diff`・`Editor`)は使わないが、作りの手本として読む。とくに `Diff` の、全文の patch を仮想化して1列に描くやり方と、語の単位の強調の付け方は、そのまま DiffLine・DiffHunk の設計の下敷きになる。

### 試しで確かめたこと

試しは決めたこと #2 より前に、gpui-kit 0.11.0 の上で作った(コードは PR に入れていない。手元の作業場所に置いた、170 行ほどの Rust と試しの flake)。

- `gpui-kit = "=0.11.0"`(中の gpui は `gpui-pre =0.3.14`)で、窓を開く hello world が動いた。
- 9000 行の `.ts` を、2 つのやり方で描いた。
  - gpui-component の `Diff`:`git diff --no-index -U1000000` の全文の patch を渡した。ファイル全体が1列に出て、消した行が赤、足した行が緑、変わった語が濃く、行の横の溝に hunk の頭の印(ボタン)が出た。
  - gpui-component の `Editor`(読むだけ):足した行に塗りと溝の線が出た。消した行は出せない。
  - どちらも tree-sitter の色分けが効いた。窓を開くまで 0.1〜1 秒、メモリはおよそ 70 MB。
- 画面の証跡は、画面収録の権限を使わず、GPUI の `Window::render_to_image`(test-support の feature)でアプリ自身が窓の中身を PNG に書き出して取った。窓が裏にあると再描画されないので、書き出しの前に `window.draw` で描き直させる必要があった。この書き出しは gpui 自身の機能なので、gpui-kit を外しても見た目の試験に使える。
- バイナリは 30 MB ほど(リリースビルド)。

そのあと lievre の側で、gpui-kit・gpui-component なしに `gpui-pre` 0.3.14 だけで組んだ(lievre#75 の試作、#77 で `packages/gpui` の crate と直下の flake に、#78 で tokens から Rust の `tokens.rs` を書き出す形に。記録は lievre の `docs/gpui-foundation.md`)。

- トークン・テーマと外観の切り替え(OS に従い、開いたまま替わる)・Button・Badge・Tabs・下の帯・1列と左右の差分・hunk の溝(上端に貼りつくチェックと `+`)まで描けた。
- 日本語の組版は行ける。折り返しと禁則・和欧の書体の切り替え・行の中央・`palt` は GPUI のままで足りた。字間と約物の詰めは自前(約物は `halt` を当てる)。見出しの字間と、等幅の中の約物の全角化はまだ。Linux は見ていない。

9000 行の CodeView(gpui-pre だけ+自前の tree-sitter)は、まだ試していない。段 0b で確かめる(「11. 作る順番」)。

### nix でのビルド

確かめたこと:

- aarch64-darwin:`rustPlatform.buildRustPackage`(`cargoLock.lockFile` だけ。`outputHashes` は要らない)で `nix build` が通り、`nix flake check` も通った。ビルドは 6〜7 分。
- Metal のシェーダー:gpui は既定ではビルドの中で Xcode の `metal` コマンドでシェーダーを焼く。`gpui-pre-platform` の `runtime_shaders` を付けると、起動したときに Metal のフレームワークが焼く。試しでは gpui-kit がこの feature を付けていて、ビルドのログに `xcrun`・`metal` の呼び出しは無かった。gpui-kit を外すので、hunk-review(または lievre)の `Cargo.toml` で自分で付ける。nixpkgs の `zed-editor` も同じ理由で `gpui_platform/runtime_shaders` を付けている。
- 出来たバイナリは `/System/Library/Frameworks` の Metal・AppKit などにだけつながり、`/usr/local` や `/opt/homebrew` を指さない。
- 手元の nix は sandbox が切ってある。`--option sandbox true` を付けたビルドも最後まで通った(Xcode に手が届かない状態でも焼ける)。ただし `--rebuild` で比べると、出来たバイナリが1回目と同じにならなかった(ビルドの再現性。Rust の darwin のビルドではよくある)。困るのはキャッシュの比較くらいなので、後で見る。
- x86_64-linux・aarch64-linux:`packages.default` と `devShells.default` の評価が通った(drv が作れた)。

確かめられなかったこと:

- linux のビルドと起動。手元に linux のビルダーが無い。gpui の linux の描画は wgpu(Vulkan)で、`wayland`・`libxkbcommon`・`libxcb`・`libX11`・`vulkan-loader`・`fontconfig`・`freetype` を要る。実行時に `LD_LIBRARY_PATH` で渡す(nixpkgs の zed と同じやり方)。CI(GitHub Actions の ubuntu)で `nix build` を流して確かめる、を最初の PR に入れる。

### API の安定性と、版を固定して付き合う方法

- gpui-pre は毎週版が出て、0.x のうちは壊れる変更が入る。試しでも、手元に取った gpui-kit の main の枝にある API が公開版に無く、書き直しになった。gpui-kit を外すので、追う相手は gpui-pre だけになる(gpui-kit の週ごとの変更には巻き込まれない)。
- 付き合い方:
  - `gpui-pre = "=0.3.14"` のように `=` で固定し、`Cargo.lock` をコミットする。
  - 上げるのは月に1度ほど、まとめて手で上げる。上げる PR では、試験と見た目の書き出し(`render_to_image`)で確かめる。renovate などの自動の上げは、gpui-pre の系統だけ止める。
  - gpui を直接さわるところを lievre の GPUI 版と hunk-review の画面の層に閉じ込め、データの層(git・gh・hunk・印・LSP)は gpui に依らない crate に分ける。版の変更が画面の層だけで済むようにする。
  - lievre の GPUI 版と hunk-review で、gpui-pre の版をそろえる(どちらかを上げたら、もう片方も上げる)。

## 2. 比べた案:Tauri 2 + CodeMirror 6

決めたこと #1 で GPUI に決まった。比べた記録として残す。

| 観点 | GPUI(gpui-pre+lievre) | Tauri 2 + CodeMirror 6 |
|---|---|---|
| コードの表示 | 自前(lievre の CodeView)。仮想化と組版は gpui にある | CodeMirror 6 がある。成熟している |
| 差分 | 自前(lievre の DiffLine・DiffHunk)。gpui-kit の `Diff` で全文の1列の表示が出来ることは確かめた | `@codemirror/merge`(6.13)の `unifiedMergeView` で、全文に消した行を差し込んで出せる |
| 色分け | tree-sitter(自前でつなぐ) | Lezer(TypeScript)。Ruby は `@codemirror/legacy-modes` で、Lezer の文法は無い |
| 大きいファイル | 仮想化。9000 行で軽い(gpui-kit で確かめた) | CodeMirror は見えている所だけ描くので、数万行でも軽い |
| タブ・一覧 | 自前(lievre) | Web の部品で作る(lievre の React 版がそのまま使える) |
| LSP | クライアントは自前 | `codemirror-languageserver` などがある。サーバーは Rust 側で起こし、IPC でつなぐ |
| 軽さ | 1つのバイナリ(30 MB ほど)。メモリは少ない | バイナリは小さいが、WebView のプロセスが要る。メモリは GPUI より多い |
| nix | Rust だけ。`buildRustPackage` 1つで済んだ | Rust と npm の2つのロックファイルと2つのビルド(`buildNpmPackage`・`cargo-tauri.hook`)。linux では WebKitGTK(`webkitgtk_4_1`)を要る |
| API の安定性 | 0.x、毎週変わる | Tauri 2 も CodeMirror 6 も安定版で、壊れる変更は少ない |
| lievre | GPUI 版をこれから作る | React 版をそのまま使える |

GPUI を選んだことの危うさ:

- **版の追従**:毎週の版で API が変わる。固定して手で上げる(上の「付き合い方」)。
- **出どころの細さ**:gpui-pre は Zed の公式の公開ではなく、gpui-component の作者が写して公開している。止まったら、Zed の git を直接指すか、写しを自分で公開することになる。
- **文書の少なさ**:API の説明は、ソースの doc コメントと example が頼り。gpui-kit のソースが一番の手本になる。
- **自前の量**:gpui-kit を使わないので、コードの表示・色分け・タブ・入力欄まで lievre で作る。段 0 が重くなる(「11. 作る順番」)。
- **linux の確かめが後になる**:手元でビルドも起動もできていない。Wayland・X11・Vulkan のまわりの不具合は、CI と実機で見るまで分からない。
- **日本語入力**:コメントを書く段で IME が要る。gpui には `EntityInputHandler` の口があるが、入力欄は自前で作り、試しでは確かめていない。

それでも GPUI を選ぶのは、要件の「軽量」と「大きいファイルを省略しない」に一番まっすぐで、nix のビルドも Rust だけで済み、ユーザーが GPUI で作ることに関心を持っているから。

## 3. 全体の形

```text
lievre-gpui(lievre の GPUI 版。別の crate)
└─ トークン → テーマ、Provider、Button・Badge・Checkbox・Kbd・Textarea、
   CodeView・DiffLine・DiffHunk・FileTab・FileListItem・StatusBar・Banner、
   色分け(tree-sitter)

hunk-review(バイナリ)
├─ app        画面の層。gpui-pre と lievre-gpui を使う
├─ core       gpui に依らない層
│  ├─ pr      gh を呼んで PR の情報を取る
│  ├─ repo    git でキャッシュの clone・worktree・差分を扱う
│  ├─ hunk    hunk を切り出し、識別子を付ける。ファイル全体の行の並びを組む
│  ├─ marks   見た印を読み書きする(XDG)
│  └─ lsp     言語サーバーを起こし、JSON-RPC で話す
└─ config     設定(XDG の toml)
```

- 起動:`hunk-review <PR>`。PR は `owner/repo#123`・`https://github.com/owner/repo/pull/123`・(手元の clone の中なら)`123` のどれでもよい。
- 外のコマンド(`git`・`gh`・言語サーバー)は、シェルを通さず、引数の配列で起こす。

## 4. 画面

画面の案(Design の canvas)に沿う。

```text
┌──────────────┬──────────────────────────────────────────────────────┐
│ hunk-review  │ #58 PR のタイトル                    [下書き 1] [送る] │
│              │ owner/repo · head → base · 3f9c2e1                    │
│ PR (4)       ├──────────────────────────────────────────────────────┤
│  a.rb    1/3 │ a.rb 1/3 │ b.rb 0/2 │ c.rb 済 ┊ lib/x.rb [PR 外]   [1列|左右] │ ← タブ
│  b.rb    0/2 ├──────────────────────────────────────────────────────┤
│  c.rb  済 2/2 │    12  12     def foo                                 │
│              │ ☑+ 20     −   old                                     │ ← hunk の溝の上端:
│ PR 外 (1)    │ ┃      20 +   new                                     │   チェックと + が貼りつく
│  lib/x.rb    │ ┃      21 +   new2                                    │ ← 溝(hunk の高さいっぱい)
│              │    30  32     end                                     │
│ 見た 3/11     ├──────────────────────────────────────────────────────┤
│ ▓▓▓░░░░░░░   │ ruby-lsp ✓ · ts-ls off · F12 定義 · ⌃- 戻る            │ ← 下の帯
└──────────────┴──────────────────────────────────────────────────────┘
```

- **左の帯**:開いているタブの一覧を、「PR」と「PR 外」(定義へのジャンプで開いたもの)の2つのグループに分けて出す。PR のファイルは、開いていなくても全部並べ、hunk の進み(`見た数/全体`、全部見たら「済」)を出す。PR 全体の進みは、段 4b でヘッダーのタイトルの下の行へ移した(段 4b の「配置と行の形」)。
- **タブ**:ファイルごとに1つ。PR のファイルのタブと PR の外のタブの間に区切りを置き、PR の外のタブには「PR 外」の印を付ける。
- **PR のファイルのタブ**:ファイルの全文を出し、変わった所を差分で見せる(hunk の外の行もたたまない)。見せ方は1列と左右を切り替えられる(下の「差分の見せ方」)。見た印は、hunk の上に行を差し込まず、hunk の左の溝に出す(下の「hunk の溝」)。`@@` の範囲の行は出さない。lievre の CodeView の上に DiffLine・DiffHunk(左右なら DiffSplit)を載せる。
- **PR の外のタブ**:言語サーバーが返した worktree 内のファイルを開く。全文を lievre の CodeView で読む。上に短い帯 `PR 外 · verify! から [戻る]` を置く。見た印は付けない。
- **定義へのジャンプ**:⌘(linux は Ctrl)を押しながらクリック、または F12。行き先が PR のファイルならそのタブを開いて行へ送り、PR の外なら PR の外のタブを開く。⌃- でジャンプ元へ戻る(戻る先は履歴で持つ)。
- **下の帯**:言語サーバーの状態(`ruby-lsp ✓`・`ts-ls off`)、キーの手引き(head は上のヘッダーに出す)。
- **キー**:j/k で次・前の hunk、Space で見たの切り替え、`v` で1列と左右の切り替えなど(一覧は「段 4 で決めたこと」)。

### 差分の見せ方:1列と左右

ヘッダの「再読込」の左に、`1列|左右` の切り替えを置く。選んだ見せ方は、タブをまたいで同じにし、`$XDG_STATE_HOME/hunk-review/diff-mode`(`unified` か `split` の1語)に覚える。切り替えても開いている位置と見た印は保つ。

```text
1列(ファイル全体に差分を差し込む)        左右(左に base、右に head)
     12  12     def foo                      12  def foo          │ 12  def foo
☑+   20     −   old_a                     ☑+ 20 − old_a         │ 20 + new_a
┃    21     −   old_b                     ┃  21 − old_b         │ 21 + new_b
┃        20 +   new_a                     ┃                     │ 22 + new_c   ← 片側に無い行は空ける
┃        21 +   new_b                        30  end            │ 32  end
┃        22 +   new_c
     30  32     end
↑ hunk の溝(行番号のさらに左)。☑ が見た印、+ がコメント。左右では溝は左の欄の左端に1本
```

- **1列**:head のファイルの全文の流れに、消した行を差し込む(変更の塊ごとに、消した行が先、足した行が後。hunk の中の文脈の行は、そのまま間に置く)。行番号の溝は古い・新しいの2列。
- **左右**:左に base(merge-base の版)、右に head の全文を並べる。文脈の行は左右の同じ高さに置く。hunk の中の変更の塊ごとに、消した行と足した行を上から順に組にして並べ、数が合わないときは、短い側に空の行を足して高さをそろえる。空の行は行番号も字も持たず、地の色だけを付ける。
- **全文**:左右でも省略しない。左は base の全文、右は head の全文が、空の行をはさんで最後まで並ぶ。hunk の外の行もたたまない。
- **1つのスクロール**:左右は1つの仮想リストの1行に、左の欄と右の欄を並べて描く。左右で別々にスクロールしないので、高さがずれない。既定では折り返さない(行の高さをそろえ、`uniform_list` で描く)。横に長い行は、左右の欄ごとに横へスクロールする。
- **見た印**:hunk の溝は、左右では左の欄のさらに左に1本だけ置き、hunk の行(左右の両方の欄)の高さいっぱいに伸ばす。印の単位も識別子も1列と同じで、切り替えても印は変わらない。
- **コメント**:左の欄の行は `LEFT`、右の欄の行は `RIGHT` として選べる。1列では、消した行が `LEFT`、文脈の行と足した行が `RIGHT`。どちらでも同じ下書きに入る(「9. コメント」)。
- **定義へのジャンプ**:head の側(1列では文脈の行と足した行、左右では右の欄)からだけ。左の欄(base)からのジャンプは、base の worktree が要るので後の段。
- **新しく足したファイル・消したファイル**:左右では、無い側の欄を空にする(全文は片側に出る)。

### hunk の溝(見た印とコメントの口)

1列・左右とも同じ形にする。

- **溝**:行番号のさらに左に、hunk の高さいっぱいの細い帯を置く。hunk の外の行には溝を描かない(場所だけ空ける)。hunk の上に行を差し込まないので、`@@` の範囲の行は無く、ファイルの行の並びは hunk の有無でずれない。
- **上端の操作**:帯の上端に、ラベルを見せない小さなチェックボックス(見た印)と、コメントの小さなボタン(`+`)を横に並べ、1行の高さに収める(図の `☑+`)。1行だけの hunk でも、操作が hunk の外にはみ出さない。
- **sticky**:hunk を縦に流して上端が画面の外に出ても、チェックボックスと `+` は画面の上端に貼りつく。hunk の下端が来たら、hunk の中に収まるように一緒に押し上げる(次の hunk の操作と重ならない)。
- **見た hunk**:チェックが入った hunk は、帯の地を選択の面(`selected`)にし、帯の左端に強調色(`accent`)の線を引く。見ていない hunk の帯は `surface-sunken` の地にする。チェックボックスの枠は、帯の地の上で 3:1(UI の部品の基準)を守る。色だけに頼らず、チェックの有無でも分かる。
- **範囲**:`@@ -20,4 +20,6 @@` は画面に出さない。チェックボックスの読み上げの名前(例:`見た: 20〜23 行 → 20〜25 行`)と、帯に重ねたときのツールチップ(`@@ -20,4 +20,6 @@`)だけで出す。どちらも hunk の範囲(文脈の行を含む)から作る。
- **キー**:Space で、いまの hunk(「段 4 で決めたこと」の「いまの hunk」。最初の hunk より上にいるときは最初の hunk)の見たを切り替える。溝のチェックボックスと `+` へ Tab で移るのは、コメントを入れる段 5 から(段 4 では Tab は何もしない。「段 4 で決めたこと」)。

GPUI での sticky の作り方:

- 差分の行は `uniform_list`(行の高さがそろった仮想リスト)で描く。各行は自分の分の溝の帯(地の色と左端の線)だけを描くので、帯は hunk の行を積み重ねて hunk の高さいっぱいになる。
- チェックボックスと `+` は行の中に描かず、`uniform_list` の `with_decoration` に渡す `UniformListDecoration` で、リストの上に重ねる層として描く。gpui はこの口に、毎フレーム「見えている行の範囲・リストの枠・スクロール量・行の高さ」を渡す(Zed のファイルの一覧の sticky も同じ口を使っている)。
- その層では、見えている範囲にかかる hunk ごとに、hunk の上端の y(`hunk の最初の行 × 行の高さ − スクロール量`)を出し、`max(上端の y, 0)` を `hunk の下端の y − 操作の高さ` で頭打ちにした位置に、`absolute` で置く。行の高さがそろっているので、計算は掛け算だけで済み、スクロールのたびに描き直しても軽い。
- 左右の見せ方でも、溝は左の欄のさらに左の1本なので、同じ層をそのまま使う。

### UI の文言の決まり

文言の元は英語にする。日本語は差し替え用の JSON で流し込む。アプリ全体が対象で、いまある日本語の文言も英語を元にして移す(段 4b の最初の PR。「段 4b の画面と印のかたち」)。

**英語の文言の決まり(`en.json`)**

- 長い文を入れない。文で説明しない(例外:断面の注記 `Later commits were force-pushed …`)。
- 状態は、名前と短い記号・語で出す。例:`ruby-lsp ✓`・`ts-ls off`・`ts-ls …`(起動中)・`ruby-lsp ✗`(落ちた)。
- ボタンやラベルも短く、1〜2 語。例:`Comment`・`Open`・`Send`・`Back`・`Draft 1`・`Outside PR`・`Viewed`・`Done`・`1-col|Split`。
- 数は `1/3`・`3/11` の形で出し、単位の語を付けない(例外:段 5 のスレッドの数 `{resolved}/{n} thread(s) resolved`・`{n} thread(s)`。数えるものが hunk と違うため)。
- 詳しいことは、要るときだけツールチップか下の帯に出す。
- 2 進のファイルは `Binary` とだけ出す。前に見たあとで中身が変わった hunk は `Changed` の印にする。

**日本語の訳の決まり(`ja.json`)**

- 英語の決まりと同じく短くする。英語より長くなるときは、語を削って合わせる。
- 定着したカタカナ語(`コメント`・`ブランチ`・`コミット`・`hunk` など)は訳さない。
- 数は英語と同じ形(`1/3`)で、「〜件」「〜個」を付けない。
- 訳せない固有名(`ruby-lsp`・`ts-ls`・ファイルの種類)は元のまま。
- 例:`コメント`・`開く`・`送る`・`戻る`・`下書き 1`・`PR 外`・`見た`・`済`・`1列|左右`・`変更`・`前回の版なし`。

### 文言の機構(i18n)

- 文言はキーで引く(例:`review.mark.viewed`)。元の英語は `locales/en.json`(元の言語のファイル。Crowdin のような「元の言語+訳」の形)。訳は `locales/ja.json` などで、同じキーに入れる。訳の無いキーは英語に戻る。
- 差し込みは `{sha}` のような名前つきの穴。数で変わる文言は `key.one` / `key.other` のように分ける(複数形の規則は言語ごと)。
- 同梱の訳は、バイナリに埋め込む(`include_str!`。Nix store は読み取り専用で、実行時にパッケージの外を読まない)。利用者が手で直したい訳は `$XDG_CONFIG_HOME/hunk-review/locales/<言語>.json` に置けば、同梱の訳をキー単位で上書きする。
- 言語は config.toml の `[ui] locale = "ja"`(既定 `auto`)、`auto` なら環境の `LC_ALL`・`LC_MESSAGES`・`LANG` の順で選び、値が空・`C`・`POSIX`・`C.UTF-8` のものは無いものとして飛ばす。どれも無ければ macOS は OS の言語設定(`AppleLanguages`)を読む(Dock から起動すると `LANG` が無いため)。`ja_JP.UTF-8` は `ja` に写す(言語の部分だけを見る)。合う訳が無ければ英語。利用者の上書きの JSON が壊れているか、穴の名前が元とずれているキーは、そのキーだけを同梱の訳(無ければ英語)に戻し、警告を標準エラーに1回出す。
- 検査(テスト):`en.json` にあって訳に無いキー、訳にだけあるキー、穴の名前が元とずれているキーを見つけて落とす(複数形は、言語ごとの規則で要るカテゴリだけを比べる。日本語は `other` だけでよく、英語の `one` に対応する訳は要らない)(訳の無いキーは警告でなく落とす。英語に戻る動きは実行時の保険)。
- 英語の元の文言の例:`前回の版なし` は `Version unavailable`、`印の hunk が無くなった` は `Marked hunk gone`、`base が動いた` は `Base moved`。
- 実装は `crates/core` に `i18n` を置き(キーの検索と複数形と穴の埋め)、app はそれを呼ぶ。コードの中に文言の文字列を直接置かない(検査で、`core`・`app` のコードの中で画面に出る日本語の文字を含むリテラルを見つける。英語のリテラルは、サーバー名やキーの表記などの正当なものも多いので、検査せず、レビューで見る)。

### 外観(ライト・ダーク)

- 既定は OS の外観(macOS のライト・ダーク、linux はデスクトップのポータルの `color-scheme`)に従う。ライトなら lievre の Paper、ダークなら Ink を使う。
- 設定で固定もできる:

```toml
[ui]
theme = "system"   # "system"(既定)・"paper"・"ink"
```

- GPUI での受け取り方:
  - 起動したときは `Window::appearance()`(窓を開く前なら `App::window_appearance()`)を読む。`WindowAppearance` の `Light`・`VibrantLight` を Paper、`Dark`・`VibrantDark` を Ink に写す。
  - 開いたままの切り替えは、根の view で `cx.observe_window_appearance(window, …)` を登録して受ける。macOS では NSApp の外観の変わり目、linux では xdg-desktop-portal の `color-scheme` の変わり目で呼ばれる(gpui-pre の中で、それぞれつないである)。
  - 呼ばれたら、設定が `system` のときだけテーマを替え、lievre のテーマ(gpui の global)を差し替えて `cx.refresh_windows()` で描き直す。`paper`・`ink` に固定しているときは何もしない。
  - 色分け(tree-sitter の capture の色)も、テーマの中のトークンから引くので、同じ差し替えで替わる。色分けをやり直す(パースし直す)必要はない。
- 色は lievre の Paper と Ink のトークンをそのまま使い、hunk-review の中で色を決めない。
- 差分の色のコントラスト(lievre の `tokens.json` の値で測った。文字と地の比):

| 文字 | 地 | Paper | Ink |
|---|---|---|---|
| `text` | `success-soft`(足した行) | 14.70 | 11.59 |
| `text` | `danger-soft`(消した行) | 14.33 | 12.18 |
| `text` | `selected`(選んだ行) | 12.39 | 9.10 |
| `success`(`+` の印) | `success-soft` | 5.48 | 7.79 |
| `danger`(`−` の印) | `danger-soft` | 5.42 | 7.05 |
| `subtle`(行番号) | `success-soft`・`danger-soft` | 5.15・5.02 | 5.75・6.05 |
| `subtle`(行番号) | `selected` | **4.34** | 4.51 |
| `muted`(行番号) | `selected` | 5.63 | 5.45 |

  - 今あるトークンで、足した行・消した行・選んだ行の本文と印は、両方のテーマで 4.5:1 を超える。
  - 選んだ行の行番号は、Paper の `subtle` が 4.34 で届かない。選んだ行では行番号を `muted` にする。
  - 足りないのは、語の単位の強調の地、空の行(左右の片側に無い行)の地、選択が足した行・消した行に重なったときの地、色分けの字の色。lievre の `tokens.json` に足す案にする(「5. 部品の出どころ」の T1〜T4)。足すときは、上の表と同じく、本文の字(`text`)と色分けの字が、その地の上で両方のテーマとも 4.5:1 を超えることを lievre の試験で確かめる。

## 5. 部品の出どころ

ユーザーの方針で、hunk-review に要る部品は hunk-review の中で作らず、lievre の部品として作る。lievre はいま React 版と TUI 版があり、GPUI 版はまだ無い(これから試作する)。lievre の GPUI 版は gpui(gpui-pre)だけの上に作り、gpui-kit・gpui-component・gpui-base は使わない(決めたこと #2)。どの部品も、gpui の `div`・`uniform_list`・`StyledText`・入力の口から組む。

### lievre から使うもの(GPUI 版にも要るもの)

画面の案で、React 版の部品をそのまま使っているもの。GPUI 版にも同じ部品を作る。

| 部品 | 画面での使い道 |
|---|---|
| トークン(`@lievre/tokens` の `tokens.json`) | 色・字・余白・角の丸み。Paper と Ink の両方を GPUI のテーマ(lievre-gpui の中の型)に写す |
| Provider(テーマ `paper`/`ink`、`typography`・`density`) | 窓の根。テーマを gpui の global に置く。OS の外観に従うとき、外観の変わり目でテーマを差し替える |
| Button | `送る`・`コメント`・`取消`・`下書きへ` |
| Badge | `下書き 1`・`PR 外`・言語サーバーの状態(`ruby-lsp ✓`) |
| Checkbox | (lievre にある、ラベル付きのもの)。溝に置く小さい形は無いので、L10 として足す |
| Textarea | コメントと返信を書く(段 5 で L12 として足した。9 の 11)。IME の口(`EntityInputHandler`)を持つ |
| Kbd | キーの手引き |

### lievre に足すもの(一覧)

画面の案から見えている、lievre に無いもの(左右の差分と切り替えも含む)。lievre の GPUI 版の部品として作り、できれば React 版・TUI 版にも同じ形を足す。下に使うのは gpui のものだけ。

| # | 部品 | 中身 | 下に使う gpui のもの |
|---|---|---|---|
| L0 | コードの表示(CodeView) | 読むだけのコードの全文の表示。行番号の溝、等幅の行、選択・コピー・検索、押した位置(行と桁)のイベント、行へ送る。全文を持ち、見えている行だけを描く | `uniform_list`、`StyledText` |
| L1 | 差分の行(DiffLine) | 行番号の溝(古い・新しいの2列)、足した行・消した行・文脈の行の地の色と `+`/`−` の印、語の単位の強調 | L0 の行 |
| L2 | hunk の溝(DiffHunk) | 行番号のさらに左の、hunk の高さいっぱいの細い帯。帯の上端に L10 と `+` のボタンを置き、sticky で上端に貼りつける。見た hunk の帯の色(`selected` の面と `accent` の線)。範囲は読み上げとツールチップだけ。hunk の上に行を差し込まない。全文を出す要件があるので、たたみはしない。1列でも左右でも使う | L1、L10、Button、`UniformListDecoration` |
| L10 | 溝のチェックボックス(GutterCheckbox) | ラベルを見せない小さいチェックボックス。溝に置く大きさで、読み上げの名前(`aria_label`)は必ず付ける。押せる範囲は見た目より広く取る。L2 の一部として作り、lievre の Checkbox と同じ状態(入・切・無効)と色を使う | `div`、AccessKit の口 |
| L8 | 左右の差分(DiffSplit) | 左に base、右に head の全文を、1つの仮想リストの1行に2つの欄として並べる。片側に無い行の空の行、左右の行番号の溝、欄ごとの横スクロール。行の中身は L1、hunk は L2 を使う | L0 の行、L1、L2、`uniform_list` |
| L9 | 見せ方の切り替え(SegmentedControl) | 1列/左右のような、2〜3 個から1つを選ぶ切り替え | `div` |
| L3 | コードの色分けのトークン | tree-sitter の capture(`keyword`・`string`・`function` など)ごとの色。`paper`・`ink` の両方で AA を満たす。tree-sitter で capture を取って L0 の字の色に写すところまでを lievre に置く | `tree-sitter`・`tree-sitter-highlight`(gpui の外) |
| L4 | 開いたファイルのタブ(FileTab) | ファイル名、進み(`1/3`・済)、PR の外の印、グループの区切り | `div` |
| L5 | 左の帯のファイルの行(FileListItem) | ファイル名、ディレクトリ、進み、選んでいる状態。グループの見出しと、全体の進みの棒 | `div`、`uniform_list` |
| L6 | 下の帯(StatusBar) | 名前と記号の状態(`ruby-lsp ✓`・`ts-ls off`)、キーの手引きを横に並べる。文は入れない | `div` |
| L11 | 浮き出し(Popover)と最小の Markdown(MarkdownText)、位置の hover のイベント | 段 4 の hover 用。窓の座標の点のそばに出す面、段落・フェンスのコード・行の中のコード・箇条書き・見出し・水平線だけの Markdown、CodeView と差分の部品(1列は `UnifiedDiff`、左右は L8)が出す `Hovered`・`HoverEnded` | `deferred`・`anchored`、`div` |
| L12・L13 | 文を書く欄(Textarea)・差分の段(DiffBlock)と溝の `+` のイベント | 段 5 で足した(9 の 11) |
| L7 | 知らせの帯(Banner) | 短い印と語(`PR 外 · verify! から`)と、`戻る` の口 | `div`、Button |

lievre の `tokens.json` に足すトークン(Paper と Ink の両方に):

| # | トークン(案) | 使い道 | 守ること |
|---|---|---|---|
| T1 | `diff-add-emphasis`・`diff-del-emphasis` | 語の単位の強調の地(`success-soft`・`danger-soft` より濃い) | `text` がこの地の上で 4.5:1 を超える |
| T2 | `diff-filler` | 左右の差分の空の行の地 | 文字は載らない。足した行・消した行・文脈の行と見分けられる明るさの差を持つ |
| T3 | `diff-add-selected`・`diff-del-selected` | 選択が足した行・消した行に重なったときの地 | `text`・`muted` が 4.5:1 を超える |
| T4 | `code-keyword`・`code-string`・`code-number`・`code-comment`・`code-function`・`code-type`・`code-constant`・`code-variable`・`code-punctuation` など | 色分けの字の色(L3) | `surface-raised`・`success-soft`・`danger-soft`・`selected`・T1・T3 のどの地の上でも 4.5:1 を超える |

- L0(CodeView)は、差分の表示(1列は L1・L2、左右は L8)と PR の外のファイルの表示の土台になる。PR の外のファイルは、差分の無い L0 で出す。
- L0〜L2・L8 は、gpui-component の `Diff` のやり方(全文の行の並びを仮想化して描く。`Diff` には1列と左右の両方がある)を手本にする。コードは写さず、lievre の部品として書く。
- tree-sitter の文法(`tree-sitter-ruby`・`tree-sitter-typescript` など)は、lievre-gpui の feature で選べるようにする。

### hunk-review だけのもの

- PR を開く・読み込み直すの流れ、タブの開け閉めと履歴(ジャンプ元へ戻る)
- hunk の識別と見た印の引き継ぎ、ファイル全体の行の並び(文脈・消した・足した)を組むところ
- LSP のクライアントと、ジャンプの行き先をタブに振り分けるところ
- gh と git の呼び出し、設定

### lievre とのつなぎ方

lievre の GPUI 版が別のリポジトリ(または lievre の中の Rust の crate)になると、hunk-review からは git の依存か crates.io の版で使う。git の依存なら、nix では `cargoLock.outputHashes` が要る。crates.io に出すなら、`=` で固定する。どちらにするかは lievre の側で決める。gpui-pre の版は、lievre-gpui と hunk-review でそろえる。

## 6. データ

### PR の head のチェックアウト

- キャッシュの clone を、リポジトリごとに1つ持つ:`$XDG_CACHE_HOME/hunk-review/repos/<host>/<owner>/<repo>.git`(bare。`--filter=blob:none` の partial clone にはしない。あとの `worktree add`・`cat-file`・`diff` が足りない blob を認証の包みを通らずに取りに行かないよう、fetch の時点で取りきる)。
- PR ごとに worktree を切る:`$XDG_CACHE_HOME/hunk-review/worktrees/<host>/<owner>/<repo>/pr-<番号>`。head の commit を detached で取り出す。
- 取り方:`git fetch origin +refs/heads/<base の名前>:refs/hunk-review/base/<base の名前> +refs/pull/<番号>/head:refs/hunk-review/pr/<番号>`。行き先のある refspec で取り、head の commit を ref で残す(gc で消えない)。フォークからの PR でも `refs/pull/<番号>/head` で取れる。
- merge-base と worktree には、gh から取った `baseRefOid`・`headRefOid` を使う(取った ref がその commit を含むことを確かめる)。
- push があったら:読み込み直すで fetch し、`LspManager::retrust` を呼んで新しい head の信頼を判定し、信頼が外れたら先に言語サーバーを止める(「8. LSP」の信頼の条件)。そのあと worktree を新しい head に `git checkout --detach` し、成功したら同じ入力で `LspManager::commit_retrust` を呼ぶ。言語サーバーには、変わったファイルを `didChangeWatchedFiles` で知らせ、開いている文書のうち中身が変わったものは `didClose`・`didOpen` で送り直す(足りなければ起こし直す)。
- ユーザーの手元の clone には書かない。手元の clone を使いたいとき(大きいリポジトリで取り直しを省きたいとき)は、設定でその clone を指し、object だけを借りる(キャッシュの clone の `objects/info/alternates`。worktree は手元の clone から切らない。「段 4 で決めたこと」の「手元の clone を使う設定」)。
- 古い worktree は、使わなくなったら消す(条件は「段 4 で決めたこと」の「古い worktree の掃除」:`unused_days`(既定 30)日使わない、または閉じた・マージした PR を 1 日以上使っていない)。`git worktree prune` も流す。

### 差分の取り方

- 差分の元は GitHub の画面と同じく、base と head の分かれ目(`git merge-base <base> <head>`)から head まで。
- git の設定に左右されないよう、fetch のほかの git(`diff`・`cat-file`・`merge-base`・`worktree`・`checkout` など)は、すべて利用者の設定を切って起こす(`GIT_CONFIG_GLOBAL=/dev/null`・`GIT_CONFIG_NOSYSTEM=1`)。`diff.interHunkContext`・`diff.noprefix` なども効かない。そのうえで `-c diff.algorithm=myers --no-ext-diff --no-color --no-textconv -M` を付ける。fetch だけは proxy や CA の設定を使うので、利用者の設定を切らない(credential は `-c credential.helper=` で切る。「7. gh の呼び出し」)。
- attributes を PR の head から読ませない(`GIT_ATTR_SOURCE` を空の tree にする)。PR の `.gitattributes` の `-diff`・`binary` で、テキストのファイルの変更を `2 進` にして隠せないようにする。2 進かどうかは、blob の中身(NUL の有無)でアプリが決める。
- ファイルの一覧:`git diff --name-status -z -M <merge-base> <head>`。
- patch の見出し(`diff --git`)の path は `-z` が効かず C の形で引用される(日本語は 8 進になる)。引用を戻してから一覧の path と突き合わせる。
- hunk の切り出し:範囲全体に `git diff -M -U3 <merge-base> <head>` を1回流し、ファイルごとに分ける(pathspec で新しい path だけにしぼると、名前を変えたファイルが全行を足した1つの hunk になるため)。これが「見た」の印の単位になる(決めたこと #4)。
- 表示:hunk の範囲と、両方の版のファイルの全文(`git cat-file blob`)から、ファイル全体の行の並び(文脈・消した・足した)を組む。hunk の外の行も、全部この並びに入れる(「全文を出す」)。全文の patch(`-U<行数>`)を git に作らせてもよい(試しはこちら)。
- 行の並びは、1列と左右の両方の元になる1つの形で持つ:塊の列。塊は「文脈」((base の行, head の行) の組の列)か「変更」(消した行の列と足した行の列)。`-U3` の1つの hunk の中にも、変更の間に文脈の塊が入りうる(6 行以内の2つの変更は1つの hunk にまとまる)。hunk は、この塊の列の中の範囲として持つ。1列は塊を順に縦に流し、変更の塊では消した行が先、足した行が後。左右は変更の塊ごとに2つの列を上から組にして、短い側を空の行で埋める。どちらの見せ方でも、hunk の識別子と行番号は同じものを指す。
- 中身はすべて手元の git から読み、GitHub の API の差分(大きいと切られる)は使わない。2 進のファイルは `2 進` とだけ出す。1 行がとても長いファイル(minify したものなど)も全文を出し、色分けを止め、横も見えている桁だけを組む。

### hunk の識別と、印の引き継ぎ

hunk の識別子は、行番号を入れず、中身だけから作る。

```text
key = sha256( path + "\0" + 消した行を並べたもの + "\0" + 足した行を並べたもの )
```

- path は新しい path(消したファイルは古い path)。行は、元のバイト列のまま(行の終わりの改行も含めて)並べる。空の行を1つ消した hunk と何も消していない hunk が同じ key にならず、終わりの改行の有無の変更も key に出る。

- 文脈の行(前後 3 行)は入れない。近くの行が変わっても、その hunk の印は消えない。
- 同じファイルに中身が同じ hunk が2つ以上あるときは、上から何番目か(`occurrence`)で分ける。
- 印には、付けたときに同じファイルにあった同じ key の hunk の個数(`count`)も保存する。
- push のあと:`(path, key, occurrence)` が印にあり、`count` も今の個数と同じなら、見たとして引き継ぐ。同じ key の hunk が増減したら、その key の hunk は見ていないに戻る。
- 個数が同じまま同じ key の hunk が入れ替わった場合や、何回かの push で個数が元に戻った場合は、見ていない hunk に印が当たることがある。
- 近くに新しい変更が入って2つの hunk が1つにまとまったとき(`-U3` で文脈が重なったとき)は、中身が変わるので「見ていない」に戻る。
- 引き継げなかった印は消さずに残す。見た印を付けると同じ `(path, key, occurrence)` の印を今の `count` で置き換え、外すと消す。前に見た hunk と行が重なる新しい hunk には `変更` の印を出す(段 4b)。その hunk で付けたときの版からの差分を見る切り替えも段 4b(下の「付けたときの版との差分」)。
- ファイルの名前が変わったとき(`-M`)は、新しい path で key を作るので、印は引き継がれない。名前の変更を追うのは後の段。

### 見た印の保存先

- `$XDG_STATE_HOME/hunk-review/marks/<host>/<owner>/<repo>/pr-<番号>.json`(既定は `~/.local/state`。macOS でも `~/Library` ではなく XDG に置く)。
- 中身の案:

```json
{
  "version": 1,
  "pr": { "host": "github.com", "owner": "o", "repo": "r", "number": 58 },
  "marks": [
    { "path": "app/models/a.rb", "key": "sha256:…", "occurrence": 0, "count": 1,
      "viewedAt": "2026-11-29T10:00:00Z", "head": "3f9c2e1…",
      "mergeBase": "a81b0c4…" }
  ]
}
```

- `mergeBase` は段 4b で足す項目(付けたときの merge-base。無い印もある。「付けたときの版との差分」)。
- 書くときは、同じディレクトリの一時ファイルに書いてから名前を替える(途中で落ちても壊れない)。
- 設定は `$XDG_CONFIG_HOME/hunk-review/config.toml`、キャッシュ(clone・worktree)は `$XDG_CACHE_HOME/hunk-review/`。パッケージのディレクトリ(Nix store)には書かない。

### 付けたときの版との差分(interdiff。段 4 のあと)

ユーザーの要望:見た印を付けた hunk が、そのあとのコミットでさらに書き換わったとき、**印を付けたときの版からの差分**だけを見たい。入れるのは段 4(ファーストパイロット)のあと(段の表の段 4b)。いまは形だけを決める。

- **`変更` の判定(段 4b で一緒に作る)**:印の `(path, key, occurrence)` が今の PR の hunk に引き継げなかった(中身が変わった)とき、印を付けた hunk の範囲は、印に持つ `mergeBase`(付けたときの merge-base の SHA)から付けたときの head までの hunk を作り直し、`key`・`occurrence` で探して得る(見つからなければ `変更` を出さない)。付けたときの head が取れないとき(下の「取れない場合」)は、この作り直しも行の対応もできないので、`変更` は決めず、その path に触れる今の hunk のうち見ていないものに `前回の版なし` の注だけを出す。削除だけの hunk(新側の行が無い)は、次の新側の行の位置に幅 0 の位置を持たせ、行を写すときも重なりを見るときも、この位置を使う。この範囲(付けたときの head での新しい側の行)を、付けたときの head から今の head への行の対応(`git diff <付けたときの head>:<path> <今の head>:<path>` の hunk から写す)で今の行に直し、今の PR の hunk の新しい側の行と重なれば、その hunk を `変更` とする。写せない(行が消えた)ときは、重なる今の hunk が無いので `変更` は出さず、そのファイルに短い注(`印の hunk が無くなった`)だけを出す(離れた hunk に `変更` を付けない)。`変更` を付けるのは、見ていない(印の無い)hunk だけで、`変更` と決める前に、重なる今の hunk の `key` が印の `key` と違うこと(count が変わっただけの同じ中身は `変更` にしない)を確かめる。同じ hunk に重なる引き継げなかった印が複数あるときは、`viewedAt` が最新の印を使う。`変更` の hunk に見た印を付けるときは、その hunk に重なる引き継げなかった印を置き換える。ただし、その印が他の見ていない今の hunk にも重なっているときは、重なる今の hunk の全部に印が付くまで、その印は残す(A→B→C と付け直しても、印と ref は増え続けない)。
- **出すもの**:`変更` の hunk に `前回から` の切り替えを足す。切り替えた hunk は、旧側を「付けたときの版」、新側を「いまの head」として、**その hunk の範囲だけ**を差し替える。見せ方は1列・左右とも、その hunk の範囲の旧側の行番号の溝には付けたときの版の行番号を出し(hunk の外の行番号は今までどおり base)、範囲の前後 3 行の文脈をつける(文脈は今の head の既にある行で、差し込まない。2列では範囲の端で左の列と旧側の溝が base の版から付けたときの版へ切り替わる)。付けたときの版との差分の hunk が PR の hunk の外へはみ出す場合は、その範囲まで切り替えを広げず、PR の hunk の範囲と重なる部分だけを出し、残りは `前回から` の外として今までの見せ方のままにする。切り替えを戻すと PR の差分(base から)に戻る。`変更` の無い hunk には出さない。ファイルは全文のままで、たたむのは足さない。
- **rebase・merge で base から来た変更**:付けたときの head と今の head を素で比べると、base で変わった行が作者の変更に混ざる。2つの head で `merge-base` が違うとき(rebase・merge した)は、`前回から` を出す前に `merge-base` が変わったことを帯に注記する(`base が動いた`)。混ざる行は避けられないので、見分けは注記に任せる(後の段で、2つの PR の差分同士の差にする)。
- **範囲の端**:`前回から` で出すのは、その hunk の範囲と重なる付けたときの版との差分の行で、消えた行(新側に位置が無い)は、上の幅 0 の位置と同じく次の新側の行の位置に置く。範囲の外の変更は出さない(切り替えの外として今までの見せ方)。2 進のファイルと、今の head で消えたファイルには `前回から` を出さない。
- **付けたときの版**:印の `head`(付けたときの SHA)の、そのファイルの内容。印の `path` は付けたときの path のまま持つ。名前が変わったファイル(引き継ぎが `-M` を追わない決まり)の interdiff は、この段では扱わない(`変更` は出ず、`前回から` も出ない。名前の変更を追う後の段と一緒にする)。
- **どのリポジトリで流すか**:アプリのキャッシュの clone で、`git diff <付けたときの head>:<path> <今の head>:<path>` を流す(「差分の取り方」と同じ呼び出し:利用者の設定を切る・`-c diff.algorithm=myers --no-ext-diff --no-color --no-textconv`・attributes を読ませない)。手元の clone を使う形(段 4 の `[clones]`。object だけ借りる)でも、付けたときの head・`mergeBase`・今の head・base の4つをキャッシュの clone に fetch して使う(手元の clone には ref を作らない)。
- **付けたときの head が取れない場合**(`push -f` や rebase で PR の head から外れたとき):
  1. 印を付けるときに、キャッシュの clone の lock がすぐ取れれば、非公開の ref `refs/hunk-review/marks/pr-<番号>/<head>` を作って、その commit を gc から守る(これまでの印には付かない)。ref を作れなかったときは印だけ書く。あとで head を取るときに commit が clone の中に見つかれば、この ref を作る。
  2. 取るときは、まず clone の中を探す(ref か、まだ消えていない object)。無ければ `+<head の SHA>:refs/hunk-review/marks/pr-<番号>/<head の SHA>` を行き先のある refspec で1回だけ fetch する。やり方は「PR の head のチェックアウト」の普段の fetch と同じ(公開のリポジトリは包みを通さず、非公開は「7. gh の呼び出し」の認証の包みを通し、`-c credential.helper=` と利用者の proxy・CA の設定の決めも同じ)。GitHub は PR の古い head も SHA で取れることが多いが、保証はない。取れれば ref ができるので、次からは clone の中で済ませる。
  3. 掃除:段 4 の古い worktree の掃除の入口に足して消すのは worktree と、**どの印の `head` も指さない** `refs/hunk-review/marks/pr-<番号>/` の ref、閉じた PR の印のファイルと ref、worktree を消すときの `refs/hunk-review/pr/<番号>`(印のファイルと ref は閉じて 30 日たったもの。worktree は段 4 の条件で決まる。下の通り。`[cleanup] closed = false` のときは、この 30 日の削除もしない)だけ。印が指す ref は、印が残る限り残す。印を付け直して `head` が新しくなると古い ref はどの印も指さなくなり、次の掃除で消える。掃除は、段 4 の掃除の入口(アプリの起動後の背景で1回・`--clean`。段 4 の worktree の条件は、開いていない・使ってから `unused_days`(既定 30)日、または閉じた・マージした PR で 1 日以上使っていない)に足して、全部の PR の印と ref を見て流す(PR を開いたとき・閉じたときには流さない)。段 4 の worktree を消すときの `refs/hunk-review/pr/<番号>` も、worktree と一緒に消す(次に開くとき fetch で作り直す)。閉じた PR の印のファイルと ref は、PR が閉じて 30 日たち、印と PR の使用の猶予が過ぎたら一緒に消す(下の「段 4b で決めたこと」。開き直した PR は閉じた扱いから外れる)。閉じた日は `gh pr view --json state,closedAt` の `closedAt` で取り、段 4 の掃除の問い合わせに足す。worktree がもう無い PR は、印のファイルの一覧から PR を引いて問い合わせる。`closedAt` や状態が取れないとき(1回の上限 20 件を超えて問い合わせなかった分も)は、段 4 の worktree と同じく、印のファイルと ref を消さない。
  4. どちらでも取れなければ、`前回から` は出さず、`変更` は決められないので、その path に触れる今の見ていない hunk に短い注(`前回の版なし`)を出すだけにする(上の「`変更` の判定」)。印は消さず、`head` はそのまま残す(あとで取れるようになったら使える)。エラーの文は「7. gh の呼び出し」と同じ伏せ字(`gh[pousr]_…`・`github_pat_…`)を通して標準エラーに出す。
- **印の側に残すもの**:`head`・`viewedAt`(既にある)と、`mergeBase`(付けたときの merge-base の SHA。足す。無い印では `変更` を出さない)。差分そのものは保存しない(古い版は git から取れるときだけ作る)。blob の oid は持たない(GitHub は oid で blob を出さず、commit から引けば足りる)。足した `mergeBase` は省いてよい項目なので、印の形は version 1 のままでよい。
- **決めないこと**:2つ前より古い版との比べ(いまの印は最後に付けた1つ)、名前の変更を追う interdiff、コメントとの関係(段 5)。
- **段 4b の実装で決めること**(ここまでの決めを崩さない細部。答えは下の「段 4b で決めたこと」):
  - ファイル末尾の削除だけの hunk には「次の新側の行」が無い。幅 0 の位置の決め方と、範囲の端に接するときを重なりとみなすか。
  - `git diff <付けたときの head>:<path> <今の head>:<path>` で path が片側に無いとき(印がファイル削除の hunk、2つの head の間でファイルが消えた・足された)の事前の確かめと、`変更` なし/`印の hunk が無くなった` のどちらにするか。
  - 印付けと掃除の競合(ref を先に作り印のファイルを後に書く間に掃除が走る):同じロック、書く順、作ったばかりの ref の猶予。
  - 取れない場合 2 の fetch の再試行の頻度(PR を開くたび・セッションごと・失敗の記録と間隔)。
  - `mergeBase` を足して version 1 のままにするとき、段 4 の読み手が未知の項目を保つか(serde の flatten など)、version を上げるか。
  - (画面の確定のあとに足した細部)印を T ごとに持つと、同じ `(path, key, occurrence)` の印が複数並ぶ。`marks.rs` の読み込みが重複を落とさないこと(version は 1 のまま、読み手が知らない項目を保つ決めと同じ)、段 4 の引き継ぎ(`head` を見ず、`(path, key, occurrence)` だけで印を引き継ぐ)で、複数の T の印のうち表示中の T の先祖のいちばん新しいものの `count` を使うこと、新しい T の印が古い T の同じ hunk を `見た` にしないこと。
  - 文言の PR④ と、core の比較の PR⑤ は、`interdiff.rs`・`marks.rs`・`repo.rs` の日本語の文言が重なる。④ を先に入れ、⑤ はそのあとの main から切る(並行しない)。
  - `mergeBase` から付けたときの head までの hunk の作り直しを、「差分の取り方」と同じ呼び出し(範囲全体・`-M -U3`・利用者の設定を切る・attributes を読ませない)にすること(key と occurrence を合わせるため)。

### 段 4b で決めたこと

上の「段 4b の実装で決めること」と、段 4 の「実装で決めること」のうち 4b に回したものへの答え。①印と ref と掃除(core)・②`変更` の判定と取得(core)は済み(#16・#17)。画面は下の「段 4b の画面と印のかたち」で確定し、残りの PR の分け方もそこに書く。最初に考えた案 A(帯 `変更 1/3` と `p` キー)は、この形に置き換えて作らない。

- **幅 0 の位置と接する端**:行の範囲は 0 始まりの半開区間 `[始, 終)`。削除だけの hunk(新側の行が無い)は、次の新側の行の位置に幅 0 の `[p, p)` を持つ。ファイル末尾なら `p` は行数(最後の行の次)。重なりは、幅のある同士なら本当に共通の行があるときだけ。幅 0 の `[p, p)` は、相手が `[s, e)` で `s <= p <= e`(端に接するのも含む)なら重なる。-U3 で文脈がつながる隣は 1 つの hunk になるので、接するだけの別の hunk は、近い削除どうしに限られ、誤検出は小さい。
- **path が片側に無いとき**:`git diff` を流す前に、付けたときの head と今の head のそれぞれで `git cat-file --batch-check` を使って blob の有無を確かめる。両方あるときに差分を取る。今の head に無い(消えた)ときは `印の hunk が無くなった` の注を出す。付けたときの head に無く今はあるとき(印がファイル削除の hunk だったか、あとで足された)は行を写せない。確認自体が失敗したファイルには、伏せ字を通した警告だけを出す。
- **印付けと掃除の競合**。clone があるときだけ `Repo::try_cache_lock` で lock を試し、取れれば握ったまま **ref を先・印のファイルを後**の順で書く。印付けは clone の lock を待たず、clone が無い場合は lock ファイルも作らない。lock が取れない場合や commit が無い場合を含め、ref を作れなければ警告をログに残して印だけ書く。のちの取得は「取れない場合」に任せる。掃除も同じ lock がすぐ取れた回に、全部の PR の印を読み直してから、どの印も指さない ref を消す。
- **取れない場合の fetch の再試行**:PR を開くとき・読み込み直すときに、clone の中に無い head は、**1 つの窓(プロセス)の中で head ごとに 1 回だけ**取りに行く。失敗の記録は保存しない(次に窓を開いたとき 1 回また試す)。成功すれば ref ができるので、以降は clone の中で済む。
- **`mergeBase` と読み手**:印の形は version 1 のまま、`mergeBase` は省ける項目。読み手が知らない項目を落とさないよう、`Mark` に `#[serde(flatten)] extra: BTreeMap<String, serde_json::Value>` を持たせ、書き戻しでも保つ。version は上げない。
- **mergeBase から付けたときの head の hunk の作り直し**:「差分の取り方」と同じ呼び出し(`Repo::diff(mergeBase, 付けたときの head)`:範囲全体・`-M -U3`・利用者の設定を切る・attributes を読ませない)で hunk を作り、`Layout::build` と同じ key・occurrence の付け方にする(別の経路を作らない)。
- **判定の読み口**: `interdiff::Review::detect(file, layout, marks, attempted)` は `Result<Detection>` を返す。`attempted` は窓の生存中に共有する `HashSet<String>`。
  同じ PR の版では `Review` を使い回し、`(mergeBase, head)` ごとの差分と head ごとの取得結果を共有する。
  `Detection { changed, note, base_moved }` の `changed` は今の hunk 番号と新側の範囲、旧・新の全文と Layout、重なる interdiff の hunk 番号を持つ。
  印は `viewedAt` の新しい順に選び、見ていない hunk がすべて決まった時点で打ち切る。`mergeBase` が無い印を含め、使えない印と重なる可能性が残る hunk では、古い印に戻らない。blob の有無の確認や旧版の hunk の作り直しが失敗したときは、伏せ字を通して警告し、すでに選んだ結果は保持する。
  注の候補が複数あるときは `前回の版なし` を優先する。選んだ印の merge-base が違えば `base_moved` を立て、head 同士の差分に範囲の重なる hunk があるときだけ `変更` を出す。
- **段 4 から回されたもの**:
  - worktree を掃除するときは取得用の `refs/hunk-review/pr/<番号>` も消し、次に開いたときの fetch で作り直す。印の head は `refs/hunk-review/marks/` で保つ。
  - `pr-<番号>.lock` は、閉じた PR の掃除(30 日)で、worktree・印のファイルと一緒に消す。
  - 閉じて 30 日以上でも、印ファイルの更新か PR の lock の更新から 1 日未満なら、印と ref を残す。
  - 状態の問い合わせは 1 回 20 件まで。同じ `gh pr view --json state,closedAt` で閉じた日も取る。worktree がある候補を先に、最後に使った時刻が古い順で調べる。使ってから 1 日未満の worktree と、印のファイルを更新してから 1 日未満の印だけの候補は問わない。残った印だけの候補は更新時刻が古い順に並べ、Unix epoch からの経過日数をその件数で割った余りだけ先頭を末尾に回す。候補が同じなら同じ日の再実行では順序が揃い、翌日は開始位置が 1 件進む。前回の位置は保存しない。
  - 直し方の「キャッシュの clone を消す」は `refs/hunk-review/marks/` も消すので、`push -f` で外れた古い head が `前回の版なし` になりうることを README に書く(ref の退避はしない)。
- **印を T ごとに持つ(⑤)**:`Marks` は `(MarkId, head)` ごとに印を持つ。`set(viewed=true)` は `(id, T)` の印を置き換え、`viewed=false` は `count` が今の hunk と同じ印を、どの T のものも消す(`is_viewed` は内容が同じなら、どの T で見ても見たとするため)。1 つの印のファイルに同じ hunk の印が T の数だけ並ぶので、version を上げない代わりに、古い版のバイナリは `(path, key, occurrence)` の重複で印のファイルを読めない(後退として受け入れる。更新は両方同時に使わない前提)。
- **年表のデータ(⑤)**:`timeline::Timeline::build` は PR のコミット(`merge-base..head`、古い順)と、印の `head` のうち先祖でないもの(`Gone`)を持つ。`Gone` の `rebased_onto_main` は、`merge-base(base, T)` が今の merge-base と違うか(object が無ければ印の `mergeBase` を比べる)。`ancestors_of(T)` は `git rev-list <T> ^<merge-base>` と年表の共通部分(merge コミットで main から入ったコミットは、T の先祖のときだけ先祖)。
- **表示中の T での判定(⑤)**:`Review` の `head`・`merge_base` を表示中の T として使う。`catchup::classify` が hunk ごとに `Viewed { last }`・`Changed { from, gone, change }`・`Never`・注に分ける。`Viewed` の `last` は、T の先祖(年表の並びでいちばん新しい T)の印、無ければ外れた T の印の `viewedAt` が新しいもの。`変更` の判定は、先祖の印を `viewedAt` の新しい順に、先祖の印で決まらない hunk にだけ先祖でない印(外れた T)を新しい順に使い、子孫の T の印は使わない。
- **任意の 2 版の比べ(⑤)**:`Review::diff_from(path, from)` が `Compare from` の `Pinned`・`main`(`from` = merge-base)・`Last viewed`(`Changed` の `from`)の共通の部品。取れない・blob が無いときは警告を出して `Unavailable` にする。
- **Compare from と比べの見せ方(⑥b)**:キー `c` で `Last`→`Pinned`→`Main`→`Last` と巡る(固定が無いときは `Pinned` を飛ばす)。固定は年表の行の Shift+クリック(もう一度で外す。年表から消えた版は自動で外れ `Last` に戻る)。`Main` 以外では、いまの hunk の範囲だけ左を始点の版(旧側の行番号は青)、右を T に差し替える(範囲の外は base のまま)。取れない始点には `Version unavailable` を出す。`Space` は、比べている hunk と重なる `base..T` の hunk に T で印を付ける(複数なら全部。全部付いていれば全部外す)。重なる比べの hunk が無いときは、`Main` と同じくいまの PR の hunk を T で切り替える。比べの hunk はあるが PR の差分に無いときだけ `Not marked` の帯を出し、`introduced`・`removed` は背景で調べる(`Esc`・hunk の移動で消す)。
- **Space の対象(⑤)**:`space::targets` は比べた hunk の T 側の行と重なる `base..T` の hunk をすべて返し、無ければ `NotMarked`。`explain_not_marked` は best effort で、`removed` = PR のコミットのうち比べる始点より後で、その範囲が最初に変わったコミット、`introduced` = その範囲が比べる始点と同じになった最初のコミット(merge-base に元からある範囲では `None`)。

### 段 4b の画面と印のかたち(ユーザー確定 2026-12-04)

画面モック:https://claude.ai/artifact/67yVm3kwkrDGEsSRKA4Gnz。採用は「Your idea 5」(年表)・「Idea 5, compare pane: Space on a change that isn't in the PR diff」(Not marked)・埋もれたコメントの先の「Your idea 3」と「Idea 3 fallback」。ほかは参考。上の「付けたときの版との差分」の `変更`・`前回から` の案のうち、判定・取得・ref・掃除はそのまま使う。見せ方(`変更` の hunk の `前回から` の切り替え)は、ここの `Compare from` の `Last viewed` に置き換わる(上の「出すもの」・「範囲の端」の切り替えの記述は、この置き換えまでの案)。

**1. 印のかたち**

- 要求:連続する hunk の移り変わりの「どこまで見たか」を記録する。どのコミットにも印を付けられること。
- 印 = `(T, base..T の差分の hunk)`。T は PR の枝のどのコミットでもよく、head に限らない。base は T ごとの merge-base。
- 始点×終点の組で印を持たない(増えるのは「印を付けた回数」だけ)。
- hunk の「最後に見た版」= その hunk に重なる印のうち、年表の並び(PR の枝の先祖の順)でいちばん新しい T。表示中の T の先祖の印だけを、まず使う。先祖の印が無い hunk は、先祖でない印(force-push で外れた T)を `viewedAt` の新しい順に使う(外れた T からの比較が出せる。年表に点線で出る)。表示中の T の子孫の T の印は使わない(逆向きの差分になるため)。重なりは、行の写しで T まで写して判定する。
- 同じ hunk(`path`・`key`・`occurrence`)の印は、T ごとに別に持つ(`(path, key, occurrence, head)` を同じ印とみなす。同じ T で付け直すと置き換わる)。いまの「同じ `(path, key, occurrence)` の印を置き換える」は、T が同じときだけに狭める。上の「`変更` の判定」の、`変更` の hunk に印を付けると重なる引き継げなかった印を置き換える決め(A→B→C で増やさない)は、この段で「T が同じ印だけ置き換える」に代わる(印は付けた T の数だけ増える。掃除は閉じた PR の 30 日で消す)。T1 の印を T2 の印で消さないので、T1 の ref は印が残る限り残る。付けた T の ref の掃除は「どの印の `head` も指さない」のままで合う。`Space` を押して印が付いている T では外す(いまの印の切り替え・外し方と同じ)。
- 印の形(`head`・`mergeBase`・`viewedAt`・`path`・`key`・`occurrence`・`count`)は変えない。`head` を「選んだ T」と読む。だから PR①②の印のファイル・非公開の ref(`refs/hunk-review/marks/pr-<番号>/<T>`)・掃除・取得・`mergeBase` の扱いはそのまま使える。
- force-push で消えたコミット:印を付けた版は ref に残るので、年表に点線で出し、そこからの比較も出せる。印を付けていない消えたコミットは残らない(出ない)。

**2. 画面**

- 左上は PR 全体の年表(上が古い。一番上は base で固定)。行は左にコミット、右に「見た」(目のアイコン+その版で印を付けた hunk の数)とコメントの数。
  - コミットを押す=その版 T で PR を出す(`Viewing` の札)。前後の版を動くキーは `,`(古い方へ)・`.`(新しい方へ)(`[`・`]` は PR のファイルの移動)。年表では現在のコミットのあとに `Gone` が並び、キーで動くときは、現在のコミットを古い方から `Gone` の群を経て head を終点とする。再読込は見ている T を保つ(外れた版が取れなくなったら head に戻り、`Version unavailable` を帯に出す)。Shift+クリックで比べる始点を固定(`Pinned`)。
  - rebase されたコミットに `Rebased onto main`。force-push で消えたコミットは点線の丸と `Kept`。表示中の T の PR の差分に描けないコメントは点線の `buried`(9 の 2)。
  - 行の形(2026-12-06。束ね役の答えが無いまま、モックに沿ってタスクが決めた):3 列の格子。左は右寄せのコミット(短い sha と題、下に `Rebased onto main`・`Pinned`)、中は縦の線と行ごとの印(base は四角の `B`、コミットは丸、消えた版は点線の丸、表示中の T は線の上の札 `Viewing`。head を出しているときも head の行に出す)、右は「見た」(目のアイコン+`{n} hunk(s)`。数は描くたびに印から数える)・`Kept`・コメントの数。T の手前でない行と、T の行の下のスレッドの行は、線を灰色にする(手前の行は、T が PR のコミットなら base と T までのコミット、T が `Gone` なら base と T とその祖先のコミット。ほかの `Gone` はいつも灰色。年表を作ったときに中身を取れなかった `Gone` の T(例:作ったあとにコメントの ref で取れるようになった版)は、祖先を引かず(`Timeline::ancestors_of` は取れない版を T だけとみる。catchup の判定と同じ)、base と T だけを手前とみる。年表を作り直せば取れる版になり、祖先も引く)。年表を作ったときに読めなかった `Gone` の行は、右の列に `Unavailable`(作ったあとにコメントの ref で取れるようになった版は `Kept`。題は年表を作り直すまで出ない)、書いた版が取れないスレッドを集めた行は右の列に `Commented version unavailable` を出す。年表の吹き出しにも、一覧とスレッドの段と同じく 9b の 1 の 2〜4(`Outdated`・隠された根・`Pending`)を当てる。当て方(吹き出しの中での畳み方と札の置き方)は段 6 ②a が決めて入れる。解決済みは上のとおり薄くして `Resolved` を添える。列の見出しは `Commits`・`You viewed · comments`。スレッドはコミットの行の下に自分の行を持ち、線の上に小さな四角(`buried` は点線)、右の列に吹き出し(`<login>`・`buried`・本文の最初の行・`+N`・`Resolved`)。年表は畳まず、`Hunks at <T>` と一緒にスクロールする(下の「配置と行の形」)。左の帯の幅は 440px。印の時刻は出さない(コミットの時刻は年表のデータに無い)。
- 左下は「`Hunks at <T>`」の一覧:`Changed since last viewed`(各行に `last viewed at <版>`、消えた版は `gone`)・`Never viewed`。この版で見たものは数だけ出して隠す。行の左のバッジは幅をそろえる。
  - 配置と行の形(2026-12-07。ユーザーが差の一覧で勧めのまま決めた):左の帯(440px)は上から年表・`Hunks at <T>`・畳める `Files (N)` で、年表と `Hunks at <T>` は一緒に縦にスクロールし(中の年表と一覧は自分ではスクロールしない。gpui はホイールをポインタの下のスクロールの入れ物すべてに渡すので、入れ子にすると両方が動く)、`Files (N)` はその下に置いて、240px までの高さの中で自分でスクロールする(選んだファイルの行まで自分で送るため)。低い窓では、年表と `Hunks at <T>` が 120px を保ち、先に `Files` の一覧が 2 行ぶんまで縮む。`Files (N)` は PR のファイルと PR 外のタブの一覧(この版で見た hunk だけのファイルや PR 外のタブへ行く道として残す。モックには無い)。行はバッジ(幅 88px。`Changed`・`New`(まだ見ていない。モックの文言)・`Note`)、`<path> L<始>–<終>`、2 行目に `last viewed at <版>`。強調する hunk の行は地の色と左の線で示す(強調する hunk は、キーの「いまの hunk」(タブごとの番号)とは別で、コメントの付け先と同じく、カーソルのある hunk か、hunk の間ならその前の hunk。最初の hunk より上では強調しない。コメントの書く欄が開いているあいだは比べが止まるので、止まった比べの hunk だけを強調し、比べが無ければ強調しない)。強調が変わっても、左の列はその行までスクロールしない(前と同じ)。一番下に `{n} hunk(s) viewed at this commit · hidden`。全体の進みは左の帯の下から、ヘッダーのタイトルの下の行 `Viewing <sha>`(head なら `head`)・`{viewed} of {total} hunks viewed here`・スレッドの解決数へ移す。
- 右は選んだ hunk の左右比較。`Compare from` は `Last viewed`(既定。hunk ごとに、その hunk を最後に見た版から)・`Pinned`・`main`(PR 全体の差分)。左に始点の版(行番号は青)、右に T。
  - `Compare from` の帯(2026-12-07):ヘッダーのボタンの並びから、`Viewing` の行の下の帯へ移す(PR のファイルのタブのときだけ)。帯には切り替え、`<始点> → <T>`(始点は、`main` なら表示中の版の merge-base、`Pinned`・`Last viewed` なら、いまのファイルで描いているか読み込んでいる比べの始点。比べが成り立たない(前の版が取れない、ファイルが無いなど)ときは差分と同じく表示中の版の merge-base)、年表があり固定が無いときは `Shift-click a commit to pin`。PR の外のタブとコメントの段では、帯を空にして高さだけ保つ。`Pinned` は常に出し、固定が無いときは押せない形(灰色)にする。帯は差分のすぐ上でなくタブの上に置く(差分の欄の上の要素の高さが hunk への送りと同じ描画で変わると、送り先の位置がずれるため。ヘッダーの中なら前と同じ)。PR のファイルを左右表示するときは、差分の上に欄の見出しを出す。左は比較元に応じて `<始点> you last viewed`・`<始点> pinned`・`<始点> main`、右は `<T> viewing`。始点と T は帯と同じ短い sha を使い、縦の区切り線を差分の行とそろえる。
- `Space`:どこから比べていても、右(T)の行と重なる `base..T` の hunk(複数なら全部)に T で印を付ける。重なる hunk が無い(始点からの変化が PR の差分に入っていない。例:途中で入れて戻した)ときは印を付けず、その行の近くに `Not marked: this change isn't in the PR diff`・どのコミットで入りどのコミットで消えたか・`Esc` で消す、を出す。
- 左右表示では、見出し・スレッド・境目の段の縦の区切り線を、差分の行の区切り線と同じ位置にそろえる。
- 文言は英語が元(上の「UI の文言の決まり」)。上の英語は元の文言の案で、実装で `en.json` に決める。

**3. コメント(段 5)とのつなぎ口。段 4b では起点を印に縛らない形にしておく**

- 段 4b の比較の部品は、`(from の版, to の版, path)` を受けて任意の 2 版の差分を返す(名前を変えたファイルでは from と to で path が違う。段 5 ② で `diff_from_paths` を足す)(印・最後に見た版・Pinned・main は、from を決める呼び方の違いだけ)。コメントは段 5 で、`original_commit_id`・`original_line`(GraphQL では `originalCommit`・`originalLine`。9 の「アンカーの版」)の版から T への断面を同じ部品で出す。
- 埋もれたコメントを押すと書いた版→T の断面を開く(`Back to timeline` で戻る。「`<sha> <メッセージ> — changed these lines →`」で挟まれたコミットを出し、`Lines changed`・`Untouched` の印を付け、「直った」とは言わない)。書いた版が取れないときは `diff_hunk` の断片だけを左に出す(`Commented version unavailable`・印は `Check by comparing`)。読んだスレッドの書いた版は ref に残す(「9. コメント」の 6)。これらは段 5。
- 未決だった 3 件(他人のコメントを年表・一覧に含めるか、`Resolve` を GitHub に返すか、返信の出し方)は、ユーザーが答えた(2026-12-04)。答えと段 5 の形は「9. コメント」。
- **head より前の T を選んだとき(ユーザー確定 2026-12-04)**:T では言語サーバーを切り、読むだけにする。定義へのジャンプ・hover は head の版のときだけ有効で、T のあいだは下の帯に `LSP off at <sha>` を出す(head に戻せば元どおり)。作業ツリーは動かさず、T の全文と差分は git から取る。T 用の worktree を別に作る形と、1 つの worktree を T にチェックアウトし直す形は採らない。T で定義を追いたい要望が出たら、読んでいる行から head の同じ場所を開く形(`Open at head`)を足す。

**PR の分け方(残り)**

PR①(#16)・②(#17)は上の形のうち、印・ref・掃除・取得・`変更` の判定(付けたときの head → 今の head の行の写し)を使う。作り直す・足すのは次の 3 つ。

- **PR④ 文言の機構(i18n)**:`core::i18n`・`locales/en.json`・`ja.json`・config の `[ui] locale`・検査。いまの日本語の文言を全部キーに移して英語を元にする(画面の見た目は日本語のまま変わらない)。先に 1 本で入れる(あとの画面の PR の文言が、最初から英語元で書けるため)。
- **PR⑤ 印を任意の T へ・比較の部品(core)**:印を付けるときの T(いまは head 固定)を引数にする(`mergeBase(T)` を計算、非公開の ref は T で作る)。`detect` の行き先を「今の head」から「表示中の T」に一般化する(T までの行の写し。最後に見た版=重なる印のいちばん新しい T)。年表のデータ(PR のコミット、rebase の見分け、消えたが ref に残るコミット)。`(from, to, path)` の差分を返す部品、`Space` の重なり判定と `Not marked` の理由(入れたコミット・消したコミット)。本物の git で、push・`push -f`・ref の消失・途中で入れて戻した履歴を作って試す。
- **PR⑥ 画面(app)**:年表・`Hunks at <T>`・左右比較・`Compare from`・`Space`・`Not marked`。大きければ ⑥a(年表と T の切り替え、`Hunks at <T>`)と ⑥b(`Compare from`・`Space`・`Not marked`)に分ける。`--capture` で before/after。

順番は docs の PR → ④ → ⑤ → ⑥。④ と ⑤ は `interdiff.rs`・`marks.rs`・`repo.rs` の文言が重なるので並行せず、順に流す(⑤ は ④ のマージのあとの main から切る)。

## 7. gh の呼び出し

- GitHub への読み書きは、すべて `gh` に任せる。アプリは GitHub の API を直接呼ばない。
- 使うもの:
  - PR の情報:`gh pr view <番号> -R <host>/<owner>/<repo> --json number,title,url,state,baseRefName,baseRefOid,headRefName,headRefOid,isCrossRepository`
  - コメント(段 5):読むのと `Resolve` は `gh api --hostname <host> graphql`、送るのは `gh api --hostname <host>` の review と返信の REST(「9. コメント」)。本文は標準入力で渡す。
- 出し先は、開いた PR の host・owner・repo をアプリが自分で引数に埋める。gh の `{owner}`・`{repo}` の置き換え(いまいるディレクトリの remote で埋まる)は使わない。
- 包むコマンドを設定で変えられる。`wrapper` を前に付けて起こす:

```toml
# $XDG_CONFIG_HOME/hunk-review/config.toml
[gh]
# 起こすのは wrapper + ["gh", 引数…]。省くと ["gh", 引数…]
wrapper = ["ghtkn", "exec", "-e", "GH_TOKEN:<app>", "--"]
```

- 非公開のリポジトリの `git fetch` も同じ包みを通す:`wrapper + ["git", "-c", "credential.helper=", "-c", "credential.helper=!gh auth git-credential", "fetch", …]`。トークンは包みのコマンドが子プロセスの環境にだけ渡し、gh が git に渡す。公開のリポジトリなら包みを通さずに取る(設定で選べる)。
- トークンを持たない・出さない:
  - アプリはトークンを読まず、`gh auth token` も呼ばない。引数にもトークンを入れない。
  - 子プロセスの環境を画面やログに出さない。
  - gh・git のエラーの文を画面に出すときは、念のため `gh[pousr]_…`・`github_pat_…` の形を伏せ字にする。
  - ログは `$XDG_STATE_HOME/hunk-review/log/` に置き、起こしたコマンドの名前と終わりのコードを残す(段 4 で、手元の clone を使わなかった理由と、掃除で消した worktree の名前・数が足される)。

## 8. LSP

### クライアント

- gpui には LSP のクライアントが無いので、自前で作る(hunk-review の core)。`lsp-types` と、標準入出力の `Content-Length` の枠を読み書きする小さな層で足りる。要る要求は `initialize`・`initialized`・`textDocument/didOpen`・`textDocument/didClose`・`workspace/didChangeWatchedFiles`・`textDocument/definition`・`textDocument/hover`・`shutdown`・`exit` から始める。
- 1つの PR の worktree につき、言語ごとに1つのサーバーを起こす。全言語で `rootUri` と `workspaceFolders` に worktree の URI を送り、フォルダー名には worktree のディレクトリ名を使う。プロセスの cwd は原則として worktree の外(空のディレクトリ)にする。asdf・mise などの shim が、PR の `.tool-versions` を読んで PR の `node` を起こさないように。信頼した Ruby だけは、ruby-lsp が bundle の組み立てに `Dir.pwd` を使うため、cwd を worktree にする。`.tool-versions`・`.ruby-version`・mise の設定を変える PR には信頼を当てず、信頼していない形では Ruby の言語サーバーを起こさない。
- lievre の CodeView は、押した位置(行と字の位置)のイベントを出すだけにし、LSP を知らない。hunk-review が位置を UTF-16 の桁に直して `textDocument/definition` を投げ、行き先のタブを開く。hover も同じく、CodeView の「位置の上に止まった」イベントから hunk-review が投げ、結果を lievre の浮き出し(Popover。段 4 の PR ①)に渡す。
- 差分の表示では、head の側の行(1列では文脈の行と足した行、左右では右の欄)だけをジャンプの元にする(消した行と左の欄は base の版なので、ジャンプしない)。

### 言語サーバーの起こし方

| 言語 | サーバー | 起こし方 | メモ |
|---|---|---|---|
| Ruby | ruby-lsp(推し) | `ruby-lsp` | nixpkgs に 0.26.3 がある。Gemfile があると、`.ruby-lsp/` に bundle を組んで `bundle install` を流す(下の「危うさ」) |
| Ruby | solargraph(予備) | `solargraph stdio` | nixpkgs に 0.57.0。gem を読まずに動ける範囲が広い |
| TypeScript | typescript-language-server(推し) | `typescript-language-server --stdio` | nixpkgs に 6.1.0。tsserver は、信頼したリポジトリ(言語サーバーの前に `npm ci` を流す)で worktree に `node_modules/typescript` があればそれ、それ以外は nix で入れた TypeScript 5(`typescript_5`、5.9.3)を `initializationOptions.tsserver.path` で渡す |
| TypeScript | TypeScript 7 の言語サーバー(様子見) | `tsc --lsp --stdio` | nixpkgs の `typescript` は 7.0.2(Go で書き直したもの)で、`--lsp` を持つ。tsserver は持たない |

### PATH を先に、nix を予備に

決めたこと #6。

- 探す順:設定の `[lsp.<言語>] command` → `PATH` → パッケージが後ろに足した nix のもの。
- 子プロセス(言語サーバー・`npm`・`git`・`gh`)に渡す `PATH` からは、相対の項目・空の項目・worktree とキャッシュの置き場の中の項目を除く(`#!/usr/bin/env node` が worktree の `bin/node` を引かないように)。コマンドを探すのも、この `PATH` から。
- 見つけたものは絶対の path にしてから起こす。その path が worktree かキャッシュの置き場の中なら断る。設定の `command` も同じに解決する。
- nix のパッケージは `wrapProgram --suffix PATH` で、`ruby-lsp`・`typescript-language-server`・`typescript_5`(予備)を足す。`--suffix` なので、プロジェクトに合わせた版(rbenv・asdf・プロジェクトの devShell など)が PATH にあれば、そちらが先に当たる。`git`・`gh` は要るものなので `--prefix` で足す。
- Ruby の言語サーバーは、プロジェクトの Ruby の版と合わないと gem を読めない。nix の ruby-lsp は予備として、PATH の ruby-lsp を先にする。

```toml
[lsp.ruby]
command = ["ruby-lsp"]          # 省くと PATH から探す
[lsp.typescript]
command = ["typescript-language-server", "--stdio"]
```

### 危うさ:PR の head のコードを読ませること

決めたこと #7。PR の head は、他人が書いたコードのこともある。

- ruby-lsp は、Gemfile を読んで bundle を組み、`bundle install` を流す。Gemfile は Ruby のコードなので、読むだけで中身が動く。
- typescript-language-server は、`node_modules` があれば、tsconfig に書かれた tsserver のプラグインを読み込む。
- 既定では依存を入れない(`bundle install`・`npm ci` を流さない)。信頼していないリポジトリでは、Ruby の言語サーバーを起こさない(`ruby-lsp off`)。ruby-lsp は bundle が無くても worktree の `**/ruby_lsp/**/addon.rb` を `require` し、solargraph も `.solargraph.yml` の `plugins` を `require` するため、どちらも PR のコードが動く。typescript-language-server には worktree の外の tsserver(nix の `typescript_5`)を渡してプラグインを読ませず、`initializationOptions.disableAutomaticTypingAcquisition: true` で型の自動の取得(`@types/*` の `npm install`)も止める。TypeScript のジャンプは、依存が無くても効く。Ruby のジャンプは「信頼する」を付けると効く。
- 設定でリポジトリに「信頼する」を付けたときだけ、Ruby の言語サーバー(ruby-lsp の bundle の組み立てを含む)と、worktree の `node_modules` の tsserver を許す:

```toml
[trust]
repos = ["github.com/owner/repo"]
```

- 信頼は base のリポジトリに付くが、読むのは head のコードなので、フォークからの PR(`isCrossRepository` が true)には信頼を当てない。信頼したリポジトリでも、フォークの PR は信頼していないときと同じに扱う。
- 依存の定義のファイル(`Gemfile`・`Gemfile.lock`・`*.gemspec`・`package.json`・`package-lock.json` など)を変える PR(renovate・dependabot など)にも、信頼を当てない。新しい版の第三者のコードが、レビューの前に動くため。
- 信頼したときは、言語サーバーを起こす前に依存を入れる(`npm ci --ignore-scripts`。ジャンプに要るのは `node_modules` の中のファイルだけ。Ruby は ruby-lsp が `bundle install` を流す)。

### 段 3a で決めたこと(core:クライアントと信頼の判定)

- **起こし方と止め方**:言語ごとに1つ、1つの PR の worktree につき1つ(上の決まりのまま)。起こすのは、その言語の最初の `definition`(または文書を開くとき)まで遅らせる。止めるのは、`shutdown` → `exit` を待ち(3 秒)、返らなければ kill。PR を閉じる・アプリを閉じる・信頼が外れたときに止める。落ちたサーバーは、次の要求で1回だけ起こし直す。サーバーの起動や初期化が失敗した場合も、その要求は失敗を返し、次の要求で1回だけ起動を再試行する。
  - アプリは終了時に `LspManager` を drop する(シグナルで落ちるときも)。core はサーバーを別のプロセスグループで起こすので、アプリの側で `SIGINT`・`SIGTERM` のときに drop を通す(段 3b)。
- **環境**:cwd は空のディレクトリ(`Runner` の `empty`)にし、信頼した Ruby だけは worktree にする。環境は `Runner::environment` で、`PATH` を掃除したものに替え、さらに `GH_*`・`GITHUB_*`・`NODE_OPTIONS`・`NODE_PATH`・`RUBYOPT`・`RUBYLIB`・`BUNDLE_*` を外す。`HOME` と XDG はそのまま(サーバーの設定・キャッシュのため)。`npm` は `npm_config_cache` を `$XDG_CACHE_HOME/hunk-review/npm` にする。
- **時間切れ**:`initialize` は 30 秒(信頼した Ruby は bundle の組み立てを含むので 180 秒)、`definition` は 5 秒、`shutdown` は 3 秒。時間切れの要求には `$/cancelRequest` を送る。`npm ci` は 5 分。成功・失敗・時間切れのいずれでも、取り残した子孫を止めるためにプロセスグループに `SIGKILL` を送り、既にグループが無い場合の `ESRCH` は無視する。
- **`definition` の行き先の分け方**:`file:` の URI だけを見て、worktree の実体の path に直す(symlink で外に出るものは「外」)。分け方は4つ。`InPr`(worktree の中で、PR で変わったファイル)、`InRepo`(worktree の中の、変わっていないファイル)、`Dependency`(worktree の中で、`node_modules`・`vendor/bundle`・`.bundle`・`.ruby-lsp` の下)、`Outside`(worktree の外、`file:` でない URI、または読めないもの。開かず、「外」とだけ返す)。サーバーが入れた TypeScript の `lib.*.d.ts`(worktree の外)も `Outside`。PR の外のタブ(段 3b)は、`InRepo` と `Dependency` を worktree から読んで開く。
- **信頼の判定の入力**:base のリポジトリ(host/owner/repo、大文字小文字を区別しない)、設定の `[trust] repos`、`isCrossRepository`、merge-base から今の head までの変更の path(名前の変更は古い path も)、symlink を変えた path。出力は `Trusted` か `Untrusted(理由)`(理由は `NotConfigured`・`CrossRepository`・`DependencyDefinition(path)`)。純粋な関数にする。
- **依存の定義のファイル**(どの深さでも、名前は ASCII の大文字小文字を区別しない):`Gemfile`・`Gemfile.*`(`Gemfile.lock` など)・`*.gemfile`・`gems.*`(`gems.rb`・`gems.locked` など)・`gemfiles/` の下・`*.gemspec`・`.bundle/` の下(`config` や `plugin/` など)・`vendor/cache/` の下・`vendor/bundle/` の下・`.ruby-version`・`.tool-versions`・`.nvmrc`・`.node-version`・`.envrc`・`package.json`・`package-lock.json`・`npm-shrinkwrap.json`・`yarn.lock`・`pnpm-lock.yaml`・`bun.lock`・`bun.lockb`・`.npmrc`・`.yarnrc`・`.yarnrc.yml`・`.pnpmfile.cjs`・`.pnp.cjs`・`.pnp.loader.mjs`。言語サーバーが読み込む設定の `tsconfig*.json`・`jsconfig*.json`・`.solargraph.yml`・`.ruby-lsp/` の下・`ruby_lsp/` の下の `addon.rb` も同じに扱う。TypeScript の SDK やプラグインの読み込み元になる `node_modules`・`.vscode/pnpify`・`.yarn`・`.pnpm` と、それらの下のファイルも同じに扱う。symlink を追加・変更・削除する PR にも信頼を当てない。差分の変更前または変更後の mode が `120000` なら、理由に path と symlink であることを含める。
  - ツール設定は、path のどの要素(ファイル名・ディレクトリ名)でも `mise*`・`.mise*`・`.rtx*`・`.rubocop*`・`.standard*` に当たるか、要素名が `rubocop`・`.streerc`・`.prototools`・`.proto` と同じなら依存の定義として扱う。`mise.<env>.toml`・`.mise.local.toml`・`mise/config.<env>.toml`・`.mise/` の下・`.rtx.local.toml`・`.config/rubocop/config.yml`・`.standard.yml`・`.proto/` の下などが当たる。安全側に倒して拡張子を問わないため、`docs/mise-en-place.md` のような通常のファイルや、一致する名前のディレクトリ配下のファイルも信頼を外す。理由には一致した変更の path を含める。
- `eval_gemfile`・`require_relative`・`.rubocop.yml` の `require:` や `inherit_from` では任意の名前のファイルを読めるため、名前の一覧で網羅することはできない。信頼の前提は、base のリポジトリの持ち主を信頼すること。依存の定義の変更を止める判定は、最もありふれた経路を塞ぐために使う。
- **push のあとの決め直し**:新しい head の変更で入力を作り直し、checkout の前に `retrust(new_input)` を呼ぶ。`Trusted` → `Untrusted` のときは Ruby と TypeScript のサーバーをその場で止め、信頼していない形に切り替える(Ruby は `off`)。checkout が成功したら、ファイル変更の通知を送る前に、同じ入力で `commit_retrust(new_input)` を呼び、信頼と変更 path を確定する。`Untrusted` → `Trusted`(依存の定義を戻した、など)なら、このときに信頼していない形で起動した TypeScript のサーバーを止め、両言語の失敗状態を消し、次の要求で信頼した形で起こす。`Trusted` のままなら、このときに lock の再確認を予約する。checkout が失敗したら `commit_retrust` は呼ばず、信頼を下げた場合はその状態を保つ。判定は累積の差分(merge-base から head)で見るので、前の push で依存の定義を変えていれば、そのあとの push でも `Untrusted` のまま。
- **依存を入れる**:信頼したときだけ、TypeScript の言語サーバーの前に `npm ci --ignore-scripts --no-audit --no-fund`(cwd は worktree。`package.json` と `npm-shrinkwrap.json` または `package-lock.json` があるときに流す。両方の lock があれば `npm-shrinkwrap.json` を使う。`node_modules/.hunk-review-lock` に使った lock の sha256 を控え、同じなら流さない)。`Trusted` のまま新しい head に切り替えるときも、次に TypeScript の文書を開くか定義を引くときに lock の sha256 を確かめる。入れ直す場合は `npm ci` の前に動いている TypeScript の言語サーバーを止め、インストールが終わってから tsserver の場所を選び直して起動する。依存の準備が失敗したら、動いている TypeScript の言語サーバーを止め、その要求は失敗を返す。次の要求で依存の準備からやり直す。Ruby は ruby-lsp が自分で `bundle install` を流すので、こちらでは何も入れない。
- **tsserver の場所**:設定の `[lsp.typescript] tsserver`(`tsserver.js` の path)→ 信頼していて worktree の `node_modules/typescript/lib/tsserver.js` があればそれ → 環境変数 `HUNK_REVIEW_TSSERVER`(nix の wrapper が `typescript_5` の `tsserver.js` を `--set-default` する)。TypeScript の `initializationOptions` には `disableAutomaticTypingAcquisition` を常に送る(信頼していなければ `true`、信頼していれば `false`)。tsserver の候補が無く起動できる場合は、`tsserver` キーだけを省く。
- **wrapper**:`--suffix PATH` に `ruby-lsp`・`typescript-language-server`・`nodejs`(`npm` と tsserver を動かす)、`--set-default HUNK_REVIEW_TSSERVER`。`git`・`gh` は `--prefix` のまま。

### 段 3b で決めたこと(画面につなぐ)

- **ジャンプの操作**:⌘(linux は Ctrl。gpui の `Modifiers::secondary()`)を押しながらクリック、または F12(その view で最後に押した位置が元)。元にできるのは head 側の行だけ(1列は文脈の行と足した行、左右は右の欄。`old` だけの行・左の欄は何もしない)。PR の外のタブ(読むだけの CodeView)の中の位置も元にできる。素のクリックは選択のまま。⌃- と、帯の `戻る` で戻る。
- **行き先の振り分け**(`Target` の4分類。純粋な関数 `route` にして試験する):`InPr` はそのファイルのタブを開いて(開いていれば切り替えて)、head の行へ送る。PR の一覧にない `InPr` と、`InRepo`・`Dependency` は PR の外のタブ(同じ path なら使い回し、行へ送る)。`Outside` はファイルを開かず、元の画面の上に帯 `外` だけを出す。答えが空なら帯 `なし`、失敗なら帯 `失敗`(詳しい文は標準エラーに出す)。複数の行き先は最初の1つ。帯は次のクリック・キー・タブの切り替えで消える。
- **PR の外のタブ**:worktree の中の path だけを、読むだけで開く(head の版)。core が worktree の中と確かめた path で、大きさは 2 MB まで、UTF-8 として読めなければ開かず帯 `読めない`。読むのは背景スレッド。見た印は付けない。全文を CodeView に出し、上に Banner `PR 外 · verify! から [戻る]`(元のタブのファイル名)。左の帯は「PR 外」のグループ、タブは `PR 外` の印と区切り。タブは閉じられる。
- **戻る**:履歴は、ジャンプの直前の (タブ, 先頭に見えていた行) の積み(深さ 50、あふれたら古いものから捨てる)。ジャンプのたびに積み、戻るで1つ取り出して、そのタブへ切り替えて行へ送る。PR の外のタブを閉じたら、そのタブを指す項は捨てる(戻る先が無ければ何もしない)。戻っても、ジャンプ先のタブは閉じない。PR のタブは head 側の行番号を控え、戻るときに新しい差分の行へ直す。PR を読み込み直したら、PR に残るタブの項を残し、PR の外のタブの項を捨てる。
- **LSP は背景スレッド**:`LspManager` は専用の1本のスレッドが持ち、画面からは要求(`definition`・`hover`・`did_open`・`retrust`・`commit_retrust`・信頼の入れ替え・止める。`K` は `hover` を起こして待つ形)を channel で渡し、答えを受けて画面を更新する。要求は1本のスレッドで処理し(定義・`K`・信頼・再読込が先、ポインタの hover は保留の枠に1つだけで、列が空のときに処理する。「段 4 で決めたこと」の「hover」)、`npm ci`(最長 5 分)や 180 秒の初期化の間も画面は止まらず、起動中は `ruby-lsp …` または `ts-ls …` と表示する。定義の答えは、新しい定義・`K` の要求が出ていたら捨てる(最後のクリックだけ効く。ポインタの hover は数えない)。状態(`ruby-lsp ✓`・`ts-ls off`)はスレッドが更新したものを画面が読む。`LspManager` を drop(最長 3 秒 × サーバー)するのも、このスレッド。
- **終わるとき**:窓を閉じるか `Review` を落とすと、スレッドに停止を伝える。アプリの終了時は join も行う(上限 10 秒)。`SIGINT`・`SIGTERM` は専用スレッドで受け、停止を待ってから `exit(128 + 番号)`。待っている間に次のシグナルが来たら、すぐにその番号で終了する。
- **PR の読み込み直し(push のあと)**:新しい head の変更で `TrustInput` を作り直し、checkout の前に `retrust`、成功したら `commit_retrust` と、変わったファイルの `did_change_watched_files`。checkout が失敗したら `commit_retrust` は呼ばない(3a の決めたとおり)。PR から外れたファイルには `did_close` を送る。LSP の作業スレッドが落ちたときは停止を確認してから checkout し、作業スレッドを作り直す。再読込中に受け付けたジャンプと信頼の操作は下の帯に待機を表示し、再読込の完了後に処理する。押した文書が変わったときは、位置の再指定を求める。
- **信頼の設定の画面**:下の帯に、言語ごとの Badge(`ruby-lsp ✓`・`ruby-lsp off`・`ts-ls off`・`ts-ls ✓`・`!`・`ruby-lsp …`・`ts-ls …`)。Ruby が `off` で、信頼の理由が `NotConfigured` のときだけ、Badge の横に `信頼する` を出す。押すと `PR のコードを動かす` と `許す`・`やめる` の2択に替わり、`許す` で保存して `LspManager` を作り直す。フォークの PR は Badge の横に `フォーク`、依存の定義を変える PR は `依存を変更` と出し、ボタンは出さない。信頼しているリポジトリには `信頼を外す` を出す(設定の `[trust] repos` に書かれたものは外せない。`設定` と出す)。`ts-ls` の信頼も同じ印(`npm ci` と worktree の tsserver)。
- **信頼の保存先**:`$XDG_STATE_HOME/hunk-review/trusted-repos`(1行に1つ、`github.com/owner/repo`、小文字。一時ファイル→rename)。`config.toml` はユーザーが手で書くものなので、アプリは書き換えない。判定には `config.toml` の `[trust] repos` と、この控えの和集合を使う(読めない・壊れているときは、この控えを空として扱い、標準エラーに出す)。読み込めない控えを更新しようとしたときは、保存の失敗を画面に出す。
- **README**:段3 の確かめを手元の手順として書く(ネットが要るので `nix flake check` には入れない)。

### 段 4 で決めたこと(ファーストパイロット)

段 4 は3つの PR に分ける(① hover と下の帯、② キー操作、③ 手元の clone と掃除)。①は lievre の PR(StatusBar・Popover・Markdown の最小・CodeView と差分の部品(UnifiedDiff・SplitDiff)の hover イベント)のマージと固定の更新を待つ。③は lievre に依らないので先に進める。

#### hover(PR ①。`K` のキーは PR ②)

- **元**:`textDocument/hover`(`K` は 5 秒、ポインタは 2 秒で時間切れ。要求は定義と同じ1本のスレッドで処理するが、ポインタの hover は後ろで述べる扱いにする)。`contents` は `MarkupContent`・`MarkedString`・その配列のどれでも受け、`MarkedString` の `{language, value}` はフェンスのコードに直す。本文を空白で切って空なら、答え無しとして扱う(出し方は後ろで述べる)。長さは 8 KB で、文字の境目で切り(途中の文字を割らない)、開いたままのフェンスは閉じて、`…` を付ける(`plaintext` は段落のまま出す)。
- **出す場所**:定義へのジャンプの元と同じ(head 側の行。1列は文脈の行と足した行、左右は右の欄、PR の外のタブも)。base の側(消した行・左の欄)では出さない。
- **出す時**:ポインタが同じ位置の上で 300 ms 止まったとき。⌘(linux は Ctrl)を押している間は出さない(ジャンプの構え)。選択のドラッグ中も出さない。キーでは、キャレットの位置で `K`(下の「キー操作」)。
- **消す時**(ポインタの hover。`K` の浮き出しは、`Esc`・キー・押した・スクロール・タブの切り替え・再読込でだけ消え、ポインタの動きでは消えない。`K` とポインタの hover は世代を別に持ち、`K` が出ている間はポインタの hover を出さない):ポインタが別の位置へ動いた・字の上から外れた・押した・スクロールした・キーを押した・タブを切り替えた・再読込のとき。浮き出しはポインタを拾わない(中へ移れない・字は選べない)。古い答えは捨てる(世代の番号。最後の要求だけ効く)。
- **サーバーを起こすか**:ポインタの hover は起こさない(`ruby-lsp ✓`・`ts-ls ✓` のときだけ問う。通りがかりで `npm ci` や bundle の組み立てを走らせない)。`K` は定義と同じく、起こして待つ。答えが空のとき、ポインタでは何も出さず、`K` では帯 `なし`。失敗は帯 `失敗`(定義と同じ)。
- **定義を待たせない**:ポインタの hover は、スレッドの要求の列に1つだけの「保留の hover」の枠で持つ(新しいものが来たら置き換え。処理中の古い hover も `$/cancelRequest` で捨てる)。定義・`K`・信頼・再読込の要求が先に処理され、hover は列が空のときだけ処理する。スレッドは応答を待つ間も要求の channel を見る(select)。処理中のポインタの hover は、新しい hover・定義・`K`・字の上から外れた・キーを押した・タブの切り替え・再読込・押した・スクロールが来たら `$/cancelRequest` を送って捨て、保留の枠も空にする。ポインタの hover の時間切れは 2 秒、`K` は定義と同じ 5 秒。
- **描き方**:lievre の `Popover` の中に、lievre の `MarkdownText`(段落・フェンスのコード・行の中のコード・箇条書き・見出し・水平線だけ。リンクは字だけ、HTML は字のまま)。コードは色分けしない。外部の Markdown の crate は足さない。
- **浮き出しの位置と大きさ**:ポインタの hover は、ポインタの右下に出す(窓の端では反対側)。`K` は、キャレットの行の下に出す。行の高さは固定(24px)なので、見えている先頭の行・スクロール量・view の枠から窓の座標を出す。そのために要る口(view の枠・先頭の行)を lievre の CodeView に足す必要が出たら、PR ② の前に lievre の PR を出す(② はそのマージを待つ)。`Popover` は最大 480×320 px で、超えた分は切る。浮き出しはポインタを拾わないのでスクロールできず、切った分は読めない(段 4 の限界。長い文は先頭だけ読める)。
- **LSP の層**:`LspManager::hover(path, position, start: bool)`(`start` が false なら、起きていないサーバーには問わず `None`)。位置は UTF-16 の桁に直す(定義と同じ)。

#### 下の帯(PR ①)

- **部品**:lievre の `StatusBar`(L6)。左(`start`)に言語サーバーの Badge と信頼の操作(いまの `lsp_status` の中身をそのまま移す)、右(`end`)にキーの手引き。head の短い SHA は上のヘッダーにあるので、帯には出さない。文は入れない。
- **PR と進み**は帯に出さない。PR は上のヘッダー、進みはヘッダーのタイトルの下の行(段 4b の「配置と行の形」。もとは左の帯の一番下)に既にあり、重ねて出さない。
- **キーの手引き**(`KeyHint`。Kbd と短い語):手引きは、効くキーだけを出す(PR ① は `F12 定義`・`⌃- 戻る`、PR ② でキーを足したら、PR のタブは `j/k hunk`・`Space 見た`・`F12 定義`・`K hover`・`⌃- 戻る`、PR の外のタブは `F12 定義`・`K hover`・`⌃- 戻る`・`⌃W 閉じる`)。`戻る` は戻る先がある間だけ。linux は `⌃` を `Ctrl` と書く(`key_label`。表示の組みは純粋な関数にして試験する)。
- **待ち**:再読込中の待機・ジャンプ・`K` の要求中は、帯の左に `…`(ポインタの hover の要求中には出さない。マウスを動かすたびにちらつくため)(いまの待機の表示を移す)。

#### キー操作(PR ②)

どれも、文を書く欄が無い段 4 では、画面のどこにいても効く(段 5 でコメントの欄が入ったら、欄にフォーカスがあるときは効かない)。

| キー | 動き |
|---|---|
| `j` / `k` | 次・前の hunk。ファイルの最後(最初)の hunk からは、次(前)のファイルの最初(最後)の hunk へ。PR のファイルだけを渡る |
| `]` / `[` | 次・前の PR のファイル(左の帯の並び)。その最初の hunk へ |
| `n` | 次の「見ていない」hunk(ファイルをまたぎ、最後まで行ったら最初に戻る)。無ければ帯 `済` |
| `Space` | いまの hunk の見たを切り替える(押しただけ。次へは進まない) |
| `v` | 1列と左右を切り替える |
| ← → ↑ ↓ / `w` `b` | キャレットを字・行・語で動かす。head 側の行だけを渡る(消した行・左の欄は飛ばす)。画面の外に出たらスクロールする |
| `F12` | キャレットの位置の定義へ(段 3b の「最後に押した位置」は、段 4 でキャレットに替わる。クリックの位置もキャレットの位置になる) |
| `⌃-` | 戻る(いまのまま) |
| `K` | キャレットの位置の hover(上の「hover」) |
| `Esc` | hover・帯を消す |
| `⌃Tab` / `⌃⇧Tab` | 開いているタブを順に切り替える(左の帯の並び。PR のタブ、PR の外のタブ) |
| `⌃W` | PR の外のタブを閉じる(PR のタブは閉じない) |

- **いまの hunk**:タブごとの hunk の番号で持つ(キャレットとは別)。キャレットが動くと、その位置を含む hunk(hunk の外なら直前の hunk、最初の hunk より上なら最初の hunk)に替わる。head 側の行が無いファイル(消したファイル)ではキャレットを出さず、番号だけで `j`・`k`・`n`・`Space` が効く。`j`・`k`・`]`・`[`・`n` は hunk の最初の head 側の行の先頭の字(空白を除く)にキャレットを置き、hunk の頭が画面の上から 1/4 の高さに来るようにスクロールする。削除だけの hunk(文脈の行は残るが、変えた行が head 側に無い)は、hunk の中の最初の head 側の行(文脈の行)に置く。(段 4b の「削除だけの hunk(新側の行が無い)」は、interdiff で行を写すための別の定義で、こことは使い分ける。)キャレットがまだ無いタブは、最初の hunk の最初の head 側の行から始める。
- **キャレットの出し方**:lievre の選択の描画を使い、キャレットの位置の1字(行末では行末の空き)を選択として出す。新しい部品は足さない。選択が無いときだけキャレットを出し、選択をしたらそちらを優先する。lievre の選択は1つなので、キャレットの1字も選択として扱われる(⌘C でその1字がコピーされる、shift+クリックの起点がキャレットになる)。キャレット専用の状態を lievre に足すのは後の段(段 4 の限界)。
- **キー配置の決め方**:vim と同じ字(`j`・`k`・`w`・`b`・`K`)を hunk・語・hover に使う。修飾キーの付いた組(⌘・⌃)は、ブラウザやターミナルの慣れ(`⌃Tab`・`⌃W`。macOS の `⌘W` は窓を閉じる慣れと分けるため使わない)に合わせた。`Tab` は溝のチェックボックスと `+` への移動のために空けておく(段 5 まで効かせない)。
- **検索**:段 4 には入れない(後の段)。
- **表示**:下の帯のキーの手引き(上)。ほかのキーの一覧は README に書く。

#### 手元の clone を使う設定(PR ③)

- **設定**:リポジトリごとに手元の clone を指す。

```toml
[clones]
"github.com/owner/repo" = "~/git/repo"   # ~ と $HOME は展開する。相対 path は断る
```

- **使い方は「物の置き場」としてだけ**:手元の clone から worktree は切らない。手元の clone を汚さないため(`git worktree add` は手元の `.git/worktrees` や refs を書くため。手元には書かない約束にする)。代わりに、キャッシュの clone の `objects/info/alternates` に手元の clone の `objects` の絶対 path を1行書き、足りない object を手元から読ませる(`git clone --reference` と同じ仕組み)。fetch は足りない分だけネットから取る。worktree・ref・差分は今までどおりキャッシュの clone で作る。大きいリポジトリの最初の fetch が、手元にある分だけ短くなる。
- **手元の clone を汚さない約束**:手元の clone に対して流す git は、読むものだけ(`rev-parse --git-common-dir`・`rev-parse --is-shallow-repository`・`remote get-url origin`・`config --get`・`config --get-regexp`)。書く操作・fetch・checkout・`status`(index を書き換える)は流さない。試験で、使ったあとの手元の clone の `.git` の中身(ファイルの一覧と中身)が変わらないことを確かめる。
- **確かめ**:path が git のリポジトリ(bare でもよい)で、`origin` の URL が設定の `host/owner/repo` と同じ(大文字小文字を区別しない、`.git` の有無・ssh と https の違いは吸収する)で、**部分 clone でも浅い clone でもない**ときだけ使う(`rev-parse --is-shallow-repository` が `false`、`config --get extensions.partialclone` が無く、`config --get-regexp '^remote\..*\.(promisor|partialclonefilter)$'` が空。どれも読むだけ。該当なしは終わりのコード 1 で返るので「無い」として扱う)。借りると fetch は手元にある object を取らないので、欠けた blob が残らないようにする。合わなければ使わず、標準エラーとログに理由を出して、いつもの取り方に進む。ただし、キャッシュの clone の `alternates` に行が既にある(前に借りたことがある)ときは、今の設定の path だけでなく、alternates の**どの行**の先も、同じ確かめ(部分でも浅くもない)を、開くたびに通す。落ちたら使わずに進むのでなく、失敗にして理由と直し方(下の「alternates は足すだけ」)を出す(部分 clone などになった手元の clone を借り続けて、共有のキャッシュを壊さないため)。
- **alternates は足すだけ**:アプリは `objects/info/alternates` に行を足す(同じ行が既にあれば足さない。fetch の前に毎回確かめる)。消さず、書き換えない。設定を外す・path を替えると、借りた object を自分のものにしていないキャッシュの clone は壊れうるので、そのときは、使う側が窓を閉じてから `$XDG_CACHE_HOME/hunk-review/repos/<host>/<owner>/<repo>.git` と `$XDG_CACHE_HOME/hunk-review/worktrees/<host>/<owner>/<repo>/` の両方を消す(次に開くと取り直し、worktree も作り直す。README に書く)。設定と合わない古い行(前の設定の path)は、借り続けて構わない(object が残っている間は動く。消えたら下の扱い)。手元で object が消えて(`gc --prune`・auto gc で到達できなくなった object)キャッシュの clone が読めなくなったときも、自動では直さず、画面に `手元の clone の object が無い` と出し、同じ直し方を標準エラーに出す(ネットワークの失敗や手元の clone の path が無いときとは、文を分ける)。手元で消えうるのは、借りた object のうち、手元の ref から届かなくなったもの(fetch の時点で手元にあったが、あとで手元のブランチを消して `prune` された、手元で fetch 済みの PR の古い head など。手元に無かったものは fetch でキャッシュ側に入るので消えない)で、見た印の head に当たりうる。起きたら手で直す。借りるのをやめたいときのための `repack` や、自動の捨て直しは、競合の組み合わせが多いので段 4 では持たない。
- **`--clone` は持たない**(共有のキャッシュに一時の借り先を書かないため)。

#### 古い worktree の掃除(PR ③)

- **対象**:`$XDG_CACHE_HOME/hunk-review/worktrees/<host>/<owner>/<repo>/pr-<番号>` だけ(名前が `pr-` と数字のものに限る)。clone・印・ログ・`refs/hunk-review/` の ref(`base/`・`pr/`・`marks/`)は消さない。
- **使用中の印**:`pr-<番号>.lock`(worktrees と同じ階層)を、開いている間、**排他の** lock(`try_lock`)で握る。開く側は 200 ms おきに最長 10 秒まで試し、取れなければ `別の窓で開いている`(または掃除中)と出して開かない(同じ PR を2つの窓で開かない。同じ worktree への再読込・`npm ci`・`worktree add` が競合しないため)。掃除も `try_lock` で待たずに取り、取れなければ使用中として飛ばす。開く側の順は、lock ファイルを無ければ作る → lock を握る → **そのあとで** fetch・worktree の確かめと作成 → 更新時刻を「いま」にする。掃除は、lock の外で状態を問い合わせ、lock を取ったあとに最後に使った時刻を確かめ直し、握るのは remove の間だけ。**lock ファイルは消さない**。最後に使った時刻は、この lock ファイルの更新時刻(開いたとき・閉じるとき・10 分ごとに更新)。lock ファイルが無い古い worktree には、掃除が最初に lock を作って時刻を「いま」にする(中身の更新時刻は読んでも変わらないので、使わない)。`--dry-run` は lock を作らず、時刻も進めず、lock の無いものは「消さない(新しい)」と数える。
- **消す条件**(どれも使用中でないこと):
  1. 最後に使ってから `unused_days`(既定 30)日たった。PR の状態は問わない。
  2. 最後に使ってから 1 日以上たち、PR が `CLOSED` か `MERGED`。状態は `gh pr view <番号> -R <host>/<owner>/<repo> --json state` で取る(1回の掃除で最大 20 件、背景の1本のスレッド。取れない・失敗は消さない)。使ってから 1 日以内のものは状態を問わず残す(マージ直後の見直しのため)。
- **消し方**:元の path を、`$cache/worktrees` の下の名前が `pr-<数字>` で、途中も含めて symlink でない(lstat)ことを確かめてから、実体にして元の path と同じことを確かめる(実体にしたあとでは symlink を見分けられない)。lock を握ったまま、キャッシュの clone で `git worktree remove --force <path>`(言語サーバーが作った `.ruby-lsp`・`node_modules` があるので force)、そのあと `git worktree prune`。`worktree remove` が失敗したときは、上の確かめを通した path だけを消してから prune する。`refs/hunk-review/pr/<番号>` は段 4 では消さない(今の head を gc から守る)。段 4b で worktree と一緒に消す(印の head は `refs/hunk-review/marks/` が持つ)。lock ファイルは消さない。
- **いつ**:アプリの起動のあと、PR を読み込み終えてから背景で1回(画面を止めない。開いている PR は対象外)。`hunk-review --clean [--dry-run]` でも流せる(窓は開かない。消すものを標準出力に出す。`--dry-run` は消さない)。
- **設定**:

```toml
[cleanup]
unused_days = 30   # 0 で、使わなかった日数では消さない
closed = true      # false で、閉じた・マージした PR を理由には消さない(worktree も、段 4b の印のファイルと ref の 30 日の削除も)
```

- **ログ**:消した worktree の名前と、消した数、手元の clone を使わなかった理由(path は出してよく、URL の認証部分は伏せる)を `$XDG_STATE_HOME/hunk-review/log/` に残す(「7. gh の呼び出し」のログの決めに足す。トークンは入れない)。画面には出さない。
- **段 4b との関係**:見た印のファイルと、非公開の ref `refs/hunk-review/marks/…`、worktree と一緒の `refs/hunk-review/pr/<番号>` の掃除は段 4b で足す(同じ掃除の入口に足す)。段 4 は worktree だけ(clone が膨らむのは段 4b まで受ける)。

#### 実装で決めること(段 4)

設計を崩さない細部は、実装で決める。決めたことは PR の本文に書く。

- キャレット・キー:PR の外のタブでの `j`/`k`/`n`/`Space`/`]`/`[`、キャレットの無いタブでの `F12`・`K` の手引き、新側の行が無い hunk と、消した行・左の欄を押したときのキャレット、再読込のときの「いまの hunk」の引き継ぎ、`]`/`[` の先に hunk の無いファイルが来たとき、`K` の浮き出しの横の位置。
- 手元の clone:キャッシュの clone を作る順(`init` → alternates → `fetch`)、alternates の行から git dir を引く方法、object が消えたときの文の出し分け。
- 掃除:`gh pr view` を「7. gh の呼び出し」の包みに通すこと、問い合わせの上限(20 件)を超えた分と 4b の `closedAt` の相乗り、「3. 全体の形」の起動に `--clean [--dry-run]` を足すか。
- 手元の clone の細部:alternates の確かめと追記を、同じリポジトリの別の PR の窓と同時にやっても壊れないようにする(リポジトリごとの lock、または一時ファイルと rename)。直し方の「キャッシュの clone を消す」が全 PR の `refs/hunk-review/marks/` も消すので、`push -f` で外れた古い head が「前回の版なし」になりうることを README に書くか、marks の ref を退避するか。手元の clone の確かめが `origin` だけなので、フォークの流れ(origin が自分のフォーク・upstream が対象)や ssh の host の別名を、どの remote でどう合わせるか。alternates のある clone の fetch が手元で走らせる `for-each-ref`(`core.alternateRefsCommand`)を、「手元の clone に流す git」の一覧に足すか、設定で止めるか。
- 掃除:`pr-<番号>.lock` は消さないので、worktree が消えた PR の lock が溜まる。4b の閉じた PR の掃除で一緒に消すか。
- 手元の clone を使わなかった理由を標準エラーにも出すので、URL の認証部分を伏せる決め(ログと同じ)を標準エラーにも掛けるか。
- 掃除:状態の問い合わせは 1 回 20 件までなので、どの PR から問うかを決める(古い順、前回の続きから、など。並びが変わらないと後ろの閉じた PR が消えない)。
- ログ:段 4 でログに手元の clone を使わなかった理由と worktree の名前を足すとき、README の「名前と終わりのコードだけを残す」の「だけ」も直す。
- 掃除:`$cache`・`~/.cache` 自体が symlink のとき、実体と元の path が合わず消せないので、根を一度実体にしてから比べるか。同じリポジトリの別の PR の窓が、共有のキャッシュの clone で同時に fetch し `refs/hunk-review/base/<base>` を同時に更新しうるので、リポジトリごとの lock を置くか。
- 掃除は remove の間 lock を握り、開く側は最長 10 秒で諦める。大きい `node_modules` の削除が 10 秒を超えたら、rename して lock を放してから背景で消すか。
- hover:`K` の浮き出しの行の高さ(24px の決め打ち)と、CodeView が渡す行の高さの整合(CodeView から読むか)。新しい F12 が、出ていた `K` の要求を捨てるか(逆は決め済み)。
- 帯:段 4 では Tab が効かないので、信頼のボタンにキーで届く道が無い(ボタンがフォーカスを持たない案を採ると完全に無くなる)。F6 で帯へ移すか、信頼にキーを当てるか。段 4 のキー(「画面のどこにいても効く」)と、信頼の確認ボタン(許す・やめる)にフォーカスが残ったときの Space の行き先。ボタンがフォーカスを持たないようにするか。

#### 確かめ(段 4 の終わり)

- 窓を操作する自動の道が無いので、app の層の試験(キー操作・hover・帯の組み)と、README の「ファーストパイロット」の手順で確かめる。手順はユーザーが自分の公開の PR で触る。
- 段 3b の残り(窓の中の ⌘クリック・画面の before/after)も、同じ手順の中で見る。

## 9. コメント(段 5)

段 4b の画面の確定(「段 4b の画面と印のかたち」の「3. コメント」)と、未決だった件へのユーザーの答え(2026-12-04・2026-12-05)を合わせた形。画面モックは「Your idea 3」(Comment)・「Idea 3 fallback」(CommentFallback)・「Your idea 5」の年表のコメント列と `buried`。

**ユーザーの答え(2026-12-04)**

- 他の人のレビューコメントも、年表と一覧に出す(自分のものに限らない)。
- アプリで `Resolve` を押したら、GitHub の会話も resolve にする(`Unresolve` も返す)。
- 返信は、年表ではスレッドの最初のコメントの 1 点にまとめ、返信の数を添える。

**ユーザーの答え(2026-12-05)**

- head でない版 T でもコメントを書ける。T ごとに 1 つのレビューにまとめて送る。force-push で外れた版(`Gone`)では書けない。
- 返信も下書きに置き、`Send` でまとめて送る。
- `Send` のときに 1 回確かめを挟む(`Send N` と `Cancel`)。
- 読んだすべてのスレッドの書いた版を ref に残す(自分のコメントに限らない)。
- `Approve` と `Request changes` も段 5 に入れる。`Send` のときに `Comment`・`Approve`・`Request changes` を選ぶ。自分の PR での扱いは下の「送る」で決めた。

### 1. コメントの元と、付ける版

- コメントは GitHub のレビューコメントのスレッド。読むのは `gh api graphql` の 1 本の問い合わせ(下の「読む」)で、スレッドごとに `path`・`diffSide`・`startDiffSide`・`originalLine`・`originalStartLine`・`isResolved`・`subjectType`・`viewerCanResolve`・`viewerCanUnresolve`、コメントごとに `fullDatabaseId`・`author.login`・`body`・`createdAt`・`originalCommit.oid`・`diffHunk`・`replyTo.fullDatabaseId`・`state` を取る(スレッドとコメントの `pageInfo` も)。id は `databaseId`(Int、32 ビット)でなく `fullDatabaseId`(BigInt。文字列で返る)を u64 に直して持つ(2^31 を超える id で壊れないように)。① ② の問い合わせは `databaseId` を読み、`state` を読んでいないので、③ で直す。
- **書いた版**(コメントを描ける版)は、スレッドの最初のコメントの `originalCommit`(以下 C)と `originalLine`(・`originalStartLine`)で決める。消えず、push で動かないので、迷わない。`line`(GitHub がいまの head に写した行)と `isOutdated` は使わない(段 6 で `isOutdated` を `Outdated` の札に使う。読み直しでは帯を出さずに当てる。9b の 1・7)。
  - `RIGHT` のスレッドは、C のファイルの行。
  - `LEFT` のスレッドは、C の merge-base(PR の base との)のファイルの行(GitHub の `LEFT` は、その版の差分の旧側を指すため)。merge-base(C) は読むたびにいまの base から求めるので、base を付け替えると版がずれうる。ずれて blob が合わなければ `buried`(断面は blob の比べか fallback)になる。GitHub の画面で 1 コミットを選んで付けた `LEFT` のコメントが merge-base(C) でなく parent(C) を指すかは ④ で確かめる。base の付け替え(base の枝が squash・rebase でマージされて自動で付け替わったとき)では、欄の merge-base(T) も同じく動くので blob が合っても付け替える前の版とは限らない。根の `diffHunk` の旧側と行の中身を比べて合わなければ `buried` にする直しを、`LEFT` のスレッドすべてに ③ か後の段で入れる。
  - 以下、この「書いた版のファイル」を**アンカーの版**と呼ぶ(`RIGHT` は C、`LEFT` は merge-base(C))。
- **名前を変えたファイル**:スレッドの `path` は C の側の名前。merge-base(C)..C で名前を変えたファイルの `LEFT` のスレッドは、merge-base(C) に `path` が無いので、段 5 では追わず `buried`(断面は fallback)にする(旧側の名前に引き直すのは後の段)。断面(9 の 4)で C..T のコミットをたどるときは、`-M` の組の名前の変更を追う(中身も変えたコミットは、その差分でアンカーの範囲を写し、範囲に重なれば挟む)。断面の右は、追った先の path の T の全文(`Since` がその path を返す。追えないとき・T が C の子孫でないときは元の path)。`FILE` のスレッドも `-M` の名前の変更を追い、追った path を触ったコミットを挟む。描けるか(9 の 2)の blob の比べは同じ `path` でだけ行うので、C のあとで名前を変えたファイルのスレッドは `buried` になる。
- 返信(`replyTo` のあるコメント)はスレッドの最初のコメントに付く。返信も同じスレッドの中に時刻の順に描く。(段 6 で、根の無いスレッドの根の代わりと返信の宛先の決まりを足す。9b の 4)
- ファイルに付けたコメント(`subjectType` が `FILE`)は行を持たない。年表と一覧には出し、差分の行の段には描かない。一覧か年表から押すと、描けるときはそのファイルを開いて差分の下の面にスレッドを出し、`buried` なら断面を開く(9 の 4「描く」)。

### 2. 描けるか(`buried`)

- スレッドは、いま画面に出ている差分の欄(1列の新旧、左右の左・右、比べの左・右)のうち、**その欄のファイルの blob がアンカーの版の同じ path の blob と同じ**ものに描く。blob が同じなら行番号もそのまま合うので、行の写しは要らない(C のあとでそのファイルを触っていなければ、head の差分にもそのまま描ける)。blob が合っても、アンカーの行がその欄の差分に無ければ `buried`。
  - 比べ(`Last viewed`・`Pinned`)の左の欄は、差し替えた hunk の範囲の行だけが始点の版で、範囲の外は base のまま。blob が合っても、アンカーの行がその範囲の外ならその欄には描かない。
  - 2 進のファイルのスレッドは、`FILE` を含めていつも `buried`(断面は `Binary`)。
  - `FILE` のスレッドで、アンカーの版にファイルが無いとき(ファイルを消した変更へのコメント)は、merge-base の blob で比べる。
- 表示中の T の PR の差分の欄(1列の新旧、左右の左・右)に描けないスレッドは `buried`。比べの左の欄に合えばそこにも描くが、`buried` の印・ピル・一覧は変えない(`Compare from` を替えても `buried` は変わらない)。年表では点線の吹き出し、差分の中では、そのファイルの先頭の帯に `N buried · open` の点線のピルにまとめる。押すと「書いた版 → T の断面」(9 の 4)を開く。
- blob の比べは `git cat-file --batch-check` で `<版>:<path>` の oid を引く(「差分の取り方」と同じ呼び出し)。アンカーの版が手元に無ければ、取る(9 の 6)まで `buried` とする。

### 3. 年表と一覧

- **年表**(段 4b の左上):スレッドごとに 1 点。置く行は C の行(`RIGHT`・`LEFT` とも)。中身は `<login>` と本文の最初の行の頭、返信があれば `+N`(返信の数)。描けないものは点線(`buried`)。解決済みのスレッドは薄くし、`Resolved` を添える。
  - C が年表に無いとき(force-push で外れた):ref に残っていれば(9 の 6)、`Gone` の並びに C の行を足し(点線の丸と `Kept`)、そこに置く。取れなければ(C が年表に `Gone` の行としてあっても中身が取れないときも)、`Gone` の並びの最後に `Commented version unavailable` の行を 1 つ作り、そこにまとめる。
  - 年表の行の右の列の数(「コメントの数」)は、その行に置いたスレッドの数(返信は数えない)。
- **`Hunks at <T>` の一覧**:一番下に `Threads (N)` の群を足す。解決していないスレッドを、`path` と行(`L120–122`。始まりと終わりの側が違う範囲は終わりの行だけ。`FILE` のスレッドは `file`)、`<login>`、描けないものは `buried` で並べる。解決済みは `N resolved · hidden` と数だけ出す(この版で見た hunk と同じ扱い)。押すと、描けるものはその行へ送り、描けないものは断面を開く。
- 全体の進み(段 4b でヘッダーのタイトルの下の行へ移した。もとは左の帯の一番下)に、解決したスレッドの数を足す(文言は9 の 10 のキー `{resolved}/{n} thread(s) resolved` が正。モックの `0 of 2 threads resolved` は同じもの)。

### 4. 描く:差分の中のスレッド、書いた版 → T の断面

- **差分の中**:スレッドはアンカーの終わりの行の下に、差分の行と同じ幅の段として差し込む(左右では、描ける側の欄の下に置き、反対の欄は空の地)。段の中は、コメントごとに `<login>`・時刻・本文(lievre の MarkdownText)、下に `Reply`・`Resolve`(解決済みは `Unresolve`)。アンカーの範囲の行番号の地の色(モックの `anc`)は断面の左の欄にだけ付ける(差分の中の溝の地は lievre に口が無いので後の段)。
  - 解決済みのスレッドは、段を畳んだ 1 行(`Resolved` と `<login>`)で出し、押すと開く(開いた見出しの `Resolved` を押すと畳む)。段の高さは中身で決まるが、2×184px で頭打ちにし、中をスクロールする。
  - 差分の下の固定の面に出すのは、`FILE` のスレッドと、押したのに段にできなかったスレッドだけ(アンカーの行が差分に無いスレッドは、9 の 2 で `buried`)。
  - 段の高さは中身で決まるので、差分の部品(lievre の UnifiedDiff・SplitDiff)に「行のあとに高さを持つ段を差し込む」口を足す(下の「lievre に足すもの」)。段は行の並びの一部で、スクロールで行と一緒に動く。全文を出す要件は変わらない(段の分だけ並びが伸びる)。
- **書いた版 → T の断面**(Your idea 3):`buried` のピル・年表の点線の吹き出し・一覧の行・キー `o`(いまのファイルの解決していない `buried` のスレッドを、path と行の順に断面を閉じて押し直すたびに巡る。ピルも同じ。解決済みは年表からだけ開く。段 6 で一覧からも開ける。9b の 1)で開く。
  - `FILE` のスレッド(行を持たない)は、スレッドを左の欄の頭に出す。T が C の先祖のときは下の決まり(`Check by comparing`)が先。挟むコミットは C..T のうち追った `path` の中身を変えたもの(名前だけの変更は挟まない)、印は挟んだコミットでなく C と追った先の T の blob で決め、違えば `Lines changed`、同じなら `Untouched`(途中で変えて戻したときは、コミットを挟んだまま `Untouched`)。C にファイルが無い(消した変更へのコメント)とき、T にあれば空の左と T の全文、どちらにも無ければ断片と `Check by comparing`。
  - 帯:`Since comment` と `Back to timeline`(`⌃-` でも戻る。断面が開いているあいだの `⌃-` は、定義へのジャンプの戻るより先に断面を閉じ、開く前のタブと位置へ戻す)。左にアンカーの版の全文(行番号は青)、右に T の全文。段 4b の比べの部品に、`Review::diff_from_paths(path, since.target_path, アンカーの版)` を渡して作る(右は名前の変更を追った先の path)。左のアンカーの行の下に、スレッドを描く。
  - スレッドの中に、C..T(`git rev-list --ancestry-path C..T`)のコミットのうち**アンカーの行を変えたもの**を、時刻の順でコメントの間に挟む:`<sha> <メッセージ> — changed these lines →`。まずアンカーの範囲を C のファイルへ写す(`RIGHT` はそのまま、`LEFT` は merge-base(C) → C の差分で写す。C で消された行は幅 0 の範囲になる。merge-base(C)..C のコミットは、コメントが指している変更そのものなので挟まない)。どのコミットが変えたかは、C..T のコミットを古い順にたどり、コミットごとの差分(親 → そのコミット、同じ呼び出し)でアンカーの範囲を写しながら、範囲に重なる変更があるかで決める(段 4b の行の写しを使う)。
  - スレッドの下に印:挟んだコミットがあれば `Lines changed`、無ければ `Untouched`。「直った」とは言わない(機械には分からない)。
  - T が C の先祖のとき(古い T を表示して、あとの版で書いたスレッドを開く)は、コミットを挟まず印は `Check by comparing`(C で足した行は T に無いので、比べると変わったように見えるため)。
  - T が C の子孫でも先祖でもないとき(rebase の前に書いたコメントを、rebase のあとの T で開くなど)と、C..T に年表に無いコミットがあるときは、コミットを挟まず、印は C に写した範囲の行の並びが T のファイルにそのまま残っているかで決める。T の中で、元の行の位置に一番近いところから上下に広げて同じ並びを探し(同じ距離なら上を先に)、見つかれば `Untouched`、無ければ `Lines changed`。上に行が入っただけでは `Lines changed` にしない。行の終わり(`\n`・`\r\n`)の違いは比べない。C に写した範囲が幅 0 のとき(消した行への `LEFT` のコメント)は、前後の 2 行の並び(ファイルの頭や終わりではある分だけ)で探し、T が空なら `Check by comparing`。
- **書いた版が取れないとき**(Idea 3 fallback):左はコメントの `diffHunk` の断片だけを出し、断片の上下は斜線の地、帯は `Commented version unavailable`、行ごとの差分は出さない、印は `Check by comparing`。右は T の全文。断片の行を右のどこに並べるかは、断片の最後の行(コメントの付いた行)と同じ中身の行を、T のファイルで `originalLine` に一番近いところから探し、見つからなければ `originalLine`(ファイルの長さで頭打ち)に合わせる。`LEFT` のコメントでは、断片の最後の行は消した行で `originalLine` も旧側の番号なので、代わりに断片の新側の行(文脈か足した行)と、その新側の行番号で合わせる。スレッドの中には、C が PR から外れて取れないと分かるとき(`original_missing`)だけ `Later commits were force-pushed · compare with the nearest lines on the right` の 1 行を挟む(fetch の失敗などほかの理由では帯だけ)。

### 5. 書く:行を選んで下書きに置き、まとめて送る

- **付け先**:差分の行の範囲(`path`、始まりと終わりの行と、それぞれの `LEFT`/`RIGHT`)。GitHub の review comment の `path`・`side`・`line`・`start_line`・`start_side` に写す(`path` は名前を変えたファイルでも PR の差分の新しい名前。旧い名前で送るとレビューごと 422 になる。1 行だけ(始まりと終わりの側と番号がどちらも同じ)のときは `start_line`・`start_side` を送らない。`line` と同じだと 422 になる。`LEFT` n → `RIGHT` n は 2 行の範囲として送る。④ で GitHub が受けることを確かめた。差分の並びで逆向きの範囲(消した旧 7 の行が足した新 5 の行より後ろに来る `LEFT` 7 → `RIGHT` 5)は 422(`Start position could not be resolved`)で断られた。範囲の選び方は差分の並びで前向きのものだけを作る。ただし送る前に下書きを当て直す判定(`in_hunk`)は向きを見ないので、base の付け替えで並びが変わった下書きなどは 422 で `Send failed` になりうる。差分の並びで前向きで番号が a > b の範囲(消した行が足した行より前に並ぶ hunk(-5 -6 -7 +5)の `LEFT` 7 → `RIGHT` 5 など)は受けることを ④ で確かめた)。
- **付けられる行**:表示中の T の PR の差分(merge-base(T)..T)の hunk の中の行だけ(GitHub は差分の外の行を受け付けず、レビューごと 422 で断る)。
  - `RIGHT`:T の側の行(1列では文脈の行と足した行、左右では右の欄、比べでは右の欄)で、hunk の中のもの。
  - `LEFT`:左の欄が merge-base(T) のときだけ(1列の消した行、左右の左の欄、`Compare from` が `main` のときの左の欄。1列・左右とも、比べの中では差し替えた範囲の外の、merge-base(T) の行だけ)。`Last viewed`・`Pinned`・断面の左の欄(T の差分の旧側でない版)からは付けられない。
  - どの hunk かは、比べ(`Last viewed`・`Pinned`)の中でも、いつも PR の差分(merge-base(T)..T)の hunk で決める。範囲の判定、溝の `+` を出す行、`a` の既定の行のどれもそう。比べの中の溝の `+`(段 4 の溝と同じく hunk の帯の上端に 1 つ)は、比べの hunk が重なる PR の hunk がちょうど 1 つのときだけ出し、その PR の hunk の付けられる最初の変えた行(比べでは `RIGHT`)に開く。付けられる変えた行が無い PR の hunk(比べの中の削除だけの hunk)には `+` を出さず、`a` は `Can't comment here`。比べの中でキャレットが無いときの `a` も同じ。
  - 範囲は 1 つの hunk の中に収める(GitHub は hunk をまたぐ範囲も断るため)。範囲の始まりと終わりの側は、同じか `LEFT` → `RIGHT`(1列で消した行から足した行まで、など)だけにする。`RIGHT` で始まり `LEFT` で終わる範囲(1列で文脈の行から下の消した行まで)は GitHub が断るはずなので、始まりの文脈の行を `LEFT` の行番号へ写して `LEFT` → `LEFT` にする。始まりが足した行(`LEFT` の番号が無い)とき、または写すと間の足した行が範囲から落ちるときは `Can't comment here` で断る(選んだ行と違う範囲に黙って付けない)。どちらも ④ で API に通して確かめる。
- **付ける版**:コメントの `commit_id` は表示中の T。T が head でなくても付けられる(GitHub は T の差分の行として受け、head までに行が変わっていれば outdated として出す)。`Gone`(PR から外れた版)では付けられない(GitHub が受けないため)。T を移っても、下書きは書いたときの T に付いたまま残る。
- **始め方**:差分の行を選び(ドラッグ・Shift+クリック。いまの選択の口)、溝の `+` を押すか、キー `a` を押す。`a` では、選択が無ければキャレットの行、キャレットも無ければいまの hunk の最初の変えた行。キャレットが削除だけの hunk の文脈の行にあるときは、その hunk の消した行の全部(`LEFT` の始まりから終わり)にする(段 4 のキャレットは head 側の行だけを渡るため)。いまの hunk も無ければ `Can't comment here`。`+` では、選択かキャレットが押した hunk の中にあるときだけそれを使い、そうでなければ押した hunk の最初の変えた行にする(残っているキャレットで別の hunk に開かない)。キーだけで消した行の途中を選ぶ手は段 5 には無い(マウスで選ぶ)。選択が付けられない行を含むときは、付けられる行だけに縮めず、帯 `Can't comment here` を出して何もしない。
- **書く欄**は 1 つの窓に 1 つだけ。書きかけがあるあいだに別の欄を開く(別の行の `+`・`a`・`Reply`)、T を替える、再読込する、タブやファイルを替えるときは、先に `Discard?` を挟む(取り消せば元の操作をやめる)。コメントの読み直し(送ったあと・`Resolve` のあと)で段を組み直すときは、欄と書きかけを保つ。
- **書く欄の形**:選んだ範囲の終わりの行の下に、スレッドと同じ段として lievre の Textarea(IME を受ける。下の「lievre に足すもの」)を差し込む。ボタンは `Add to draft`(`⌘Enter`。linux は `Ctrl+Enter`)と `Cancel`(`Esc`)。`Cancel` で書きかけを捨てる前に、空でなければ `Discard?` の確かめを挟む(もう一度 `Esc` か `Discard` で捨てる)。
  - 欄にフォーカスがあるあいだは、画面のキー(`j`・`k`・`Space`・`c`・`v` など)は効かない(段 4 の決めのとおり)。
- **下書き**:`Add to draft` で、手元の下書きのファイルに書く(下の「下書きの保存」)。下書きの行番号は書いた T のものなので、差分に描くのは書いた T を表示しているときだけ(比べの中では、`LEFT` の下書きは差し替えた範囲の外にだけ描く)。force-push で外れた T でも、年表に印の `Kept` の行として残っていれば、その T を表示したときに `Gone` の印で描き `Delete` だけを出す。ほかの T では年表(書いた T の行)と一覧だけに出す。下書きは差分の中に、スレッドと同じ段に `Draft` の印を付けて描き、`Edit`・`Delete` を出す。年表には書いた T の行に、一覧には `Threads` の群に `Draft` として出す。上のヘッダーに `Draft N`(N は全部の T の下書きの数)と `Send`。
- **返信**:スレッドの `Reply` で、スレッドの下に同じ欄を出す。返信も下書きに置き、`Send` でまとめて送る(下書きに貯めて `Send` で出す流れは GitHub の「Start a review」に近いが、返信は 1 件ずつ届く)。
- **送る**:`Send` を押すと確かめの段に替わる(外に出る操作なので 1 回挟む。信頼の `許す`・`やめる` と同じ形)。確かめの段には、レビューの種類の切り替え(lievre の Button の並び:`Comment`・`Approve`・`Request changes`。選んだものを強調する。Segmented には項目ごとの押せない形とツールチップの口が無いので使わない。既定は `Comment`)、まとめの本文の欄(Textarea。空でよい。placeholder `Summary`)、`Send N` と `Cancel` を出す。`Send N` の N は送る下書き(コメントと返信)の数(0 件で `Approve`・`Request changes`・本文だけの `Comment` を送るときは `Send review`)。GitHub に自分の `PENDING` のレビューがあるあいだは(下の「読む」)、帯 `Pending review on GitHub` を出したまま `Send` を押せない(返信が PENDING のレビューに吸い込まれて届かないおそれがあるため)。`Gone`(force-push で消えた T)の下書きと、行き場の無い返信の下書き(根のコメントが読んだスレッドに無い。消された、など)は、送れないので N に数えず送る列から外し、確かめの段に `{count} can't be sent` とそれらの下書きの一覧(`Delete` つき)を出す。差分や年表に描く場所が無いことがあるので、`Delete` はここでも出す。
  - ヘッダーの `Send` は、PR を開いていて、自分の `PENDING` のレビューが無ければいつも押せる。最後のコメントの読みが失敗しているあいだは、自分の PR か・`PENDING` があるかが分からないので押せない(`Approve`・`Request changes`・本文だけの `COMMENT` は下書き無しでも出せるため)。既定の種類はいつも `Comment`(承認は取り消せないので、選ばない限り出さない)。確かめの段の `Send N`/`Send review` は、`Comment` では送れる下書きが 0 件でまとめの本文が空のあいだ押せない(自分の PR で下書きが 0 件なら、まとめを書くまで押せない)。
  - `Request changes` は GitHub がまとめの本文を求めるので、本文が空のあいだ `Send N` を押せず、欄の下に `Request changes needs a summary`。
  - **自分の PR**(PR の author が `viewer.login` と同じ)では、GitHub が `Approve`・`Request changes` を受けない(422)ので、切り替えの 2 つを `disabled` にし、ツールチップ(アプリで付ける) `Not available on your own pull request`。
  - `Approve`・`Request changes` は、PR のいまの head に付ける(古い T を承認しても GitHub では古い版への承認になるため)。head が動いていたときの扱いは下の「送る直前」。下書きのうち、head の T のものはこのレビューに入れ、ほかの T の下書きは先に `COMMENT` のレビューで送る。
  - 表示中の T が head でないとき(年表で head でない行を選んだとき)に `Approve`・`Request changes` を選ぶと、確かめの段に `Reviews <head の短い sha> (latest)` の 1 行を出す(見ている版でなく head に付くことを知らせる)。
  - 送る直前に、PR の `headRefOid` と `reviews(states: PENDING)` を読み直す。`PENDING` のレビューができていれば何も送らず帯 `Pending review on GitHub` を出す(返信を先に送るので、読んだあとに GitHub の画面で始めたレビューに吸い込まれないように)。head が読み込んだときから動いていたら、`Approve`・`Request changes` では何も送らず帯 `New commits were pushed · reload` を出す(読み込み直してから選び直す)。`Comment` では、読み直した head が読み込んだときの head の子孫なら送り(各レビューは書いた T に付くので、付け先は変わらない)、子孫でない(force-push で T が外れうる)なら何も送らず同じ帯を出す。本文だけのレビューの `commit_id` は、送る直前に読み直した head。
  - 送る順は、返信(2)を先に、レビュー(1)を古い T から、まとめの本文を載せるレビューを最後にする。
  1. 新しいコメントを、`commit_id`(T)ごとに 1 つのレビューにまとめて送る:`gh api --hostname <host> -X POST repos/<owner>/<repo>/pulls/<番号>/reviews --input -`。本文(`commit_id`・`event`・`body`・`comments`)は標準入力で渡し、引数に載せない。`event` を必ず入れる(省くとレビューは `PENDING` のまま残り、届かない)。`COMMENT` のレビューを古い T から送り、選んだのが `Approve`(`APPROVE`)・`Request changes`(`REQUEST_CHANGES`)なら、最後に head の T のレビューをその `event` とまとめの本文で送る(head の下書きが無ければ `comments` は空)。`Comment` を選んだときは、まとめの本文を最後の(head に近い)レビューの `body` に入れる。送れるコメントの下書きが無い(返信だけか 0 件か `Gone` だけの)ときにまとめが空でなければ、head に `comments` が空の `COMMENT` のレビューを作って本文を載せる。途中のレビューか返信が失敗したら、そこで止め、残り(`Approve`・`Request changes` のレビューを含む)は送らない(送れていないコメントを残したまま承認しない。二重送りの説明とも揃う)。まとめの本文は下書きのファイル(`review`)に持ち、まとめを載せたレビューが通った直後に消す(失敗しても書き直さずに済み、通ったまとめを二重に送らない)。種類は残さず、次の `Send` でもいつも `Comment` から選び直す(承認を知らずに出さないため。段 6 で、まとめと一緒に種類も残す形に替える。9b の 8b)。何も送らずに止めたとき(送る直前の確かめ)は `review` を書かない。古い T の `COMMENT` のレビューは `body` が空で `comments` だけを持つ。`Comment` でまとめが空なら、最後のものを含めてどのレビューも `body` が空になる。GitHub が空の `body` の `COMMENT` を受けることは ④ で確かめた(受けなかったときの逃げ道は定数と切り替えだけ残す。逃げ道では、まとめは最後のレビューにだけ載せ、`body` が空になるレビュー(まとめが空なら最後のものも)には決まった短い本文 `Comments on {sha}` を入れる。GitHub に送る文なので訳さず英語で固定する)。
  2. 返信は 1 件ずつ(レビューより先に送る):`gh api --hostname <host> -X POST repos/<owner>/<repo>/pulls/<番号>/comments/<最初のコメントの fullDatabaseId>/replies --input -`(本文は `{"body": …}` を標準入力で)。(宛先は段 6 で「`PENDING` でなく `fullDatabaseId` のある、返信でない最初のコメント」に替える。9b の 4)
  3. 送れたものから下書きのファイルから消す(レビュー 1 つ・返信 1 件ごとに、送れた直後に消して書き戻す)。失敗したものは残し、帯 `Send failed` を出し、伏せ字を通したエラーの文を標準エラーに出す。送れたかどうかが分からない失敗(時間切れなど)も残すので、もう一度送ると二重になりうる。失敗のあとも、送れていたかを画面で確かめられるようコメントを読み直す。その旨は README に書く。
  4. 1 が 422 で断られたら、`reviews(states: PENDING)` を読み直し、あれば帯 `Pending review on GitHub`(GitHub の画面で送るか消してもらう)、無ければ `Send failed` と断られたレビューの T(`Reviews {sha}`)を出す(下書きの行が差分の外になった、など)。送る前に下書きを merge-base(T)..T の hunk に当て直し、外れたものを `{count} can't be sent` に回すかは ③ で詰める。ほかに ③ で詰めるもの:最初の読みが終わるまで `Send` を押せなくするか、`Comment` で head が動いたときの子孫の確かめ方(clone に無い head を fetch するか compare の API か、確かめの失敗の扱い)、`Discard?` の対象(書きかけのまま `Send`、確かめの段のまとめ)とまとめの欄の `⌘Enter`、`Tab` で別の hunk の溝に渡ったらその hunk をいまの hunk にするか、`LEFT` の下書きに merge-base を控えて base の付け替えで当て直すか、`Discard?` の対象に窓を閉じる・断面を開く・`Compare from` を替えるを足すか、`Send` と確かめの段にキーで届く道、`APPROVE`・`REQUEST_CHANGES` を送る直前にも `headRefOid` を読み直すか、`Comments on {sha}` をコードの定数に置き(en.json・ja.json に入れない)短い sha にするか、`submit`・`reply` の失敗の種類(断られた・送れたか分からない・ほか)、行の無い `Gone` の T の下書きは一覧と確かめの段だけに出すこと、年表に無い C が読み込んだときの head の子孫(開いたあとに push されたコミット)なら外れたと扱わず `New commits were pushed · reload` を出すこと、`viewerCanReply` を読んで `Reply` を出し分けるか、側の違う範囲(`LEFT` a → `RIGHT` b)で a > b を GitHub が受けるか(④ で確かめた。差分の並びで前向きなら受け、逆向きは断られる)、削除だけの hunk で `+` も `a` と同じく消した行に開くか、下書きを年表の行の数と `Threads (N)` に数えるか、下書きの JSON に `kind` の札を足すか、`fullDatabaseId` の無い GitHub Enterprise Server で `databaseId` に戻す道、名前を変えたファイルの `LEFT` は `Can't comment here` にするか(読む側が merge-base(C)..C の名前の変更を追えるようになるまで。送った直後に `buried` になるため)。
  5. 送ったあとは、コメントを読み直す(下の「読む」)。
- **`Resolve`**:`Resolve`・`Unresolve` は、読んだスレッドの `viewerCanResolve`・`viewerCanUnresolve` が真のときだけ出す(書き込み権の無い PR では出さない)。スレッドの `Resolve` は、下書きにせず、押したときに `gh api --hostname <host> graphql -f query=… -f threadId=<id>` で `resolveReviewThread(input: {threadId})` を送る(`Unresolve` は `unresolveReviewThread`)。返った `isResolved` で画面を直し、`can_resolve`・`can_unresolve` も入れ替える(解決できた人は戻せる、と見なす。正しい値は読み直しで取る。④ で確かめる)。失敗は帯 `Resolve failed`(`Unresolve` は `Unresolve failed`)で、GitHub 側では通っていることがあるので、失敗でもコメントを読み直す。

### 6. 書いた版を手元に残す(非公開の ref)

- 印と同じく、スレッドのアンカーの版のもとになる C を `refs/hunk-review/comments/pr-<番号>/<C>` で gc から守る。自分のコメントに限らず、読んだすべてのスレッドの C を守る(他の人のコメントも年表に出すので。ref は C ごとに 1 つで、数はコミットの数で頭打ち)。
- 作る時:コメントを読んだとき、clone の中に C があれば作る。無ければ、印の「取れない場合」と同じ fetch(`+<C>:refs/hunk-review/comments/pr-<番号>/<C>`、1 つの窓の中で C ごとに 1 回だけ)で取る。`Send` で送るときは、T を先に ref にする(送ったあとで force-push されても、自分のコメントの版が残る)。lock は `Repo::try_cache_lock_for` で 2 秒まで待ち、取れなければ警告して ref なしで進む。
- 消す時:閉じた PR の掃除(30 日。印と同じ条件と `[cleanup] closed`)で、`refs/hunk-review/comments/pr-<番号>/` をまとめて消す。開いている PR の ref は消さない(コメントが消されても、次に閉じたときの掃除で消える)。
- 下書きの T は、送るまでは ref にしない(PR から外れた T には送れないので、守っても使えない。下書きが残っているあいだに force-push で消えた T の下書きは、送れないので `Gone` の印を付けて残し、`Send` の確かめの段の一覧に `Delete` だけを出す)。

### 7. 読む

- `gh api --hostname <host> graphql -f query=… -f owner=… -f name=… -F number=… -f cursor=…` で、`repository.pullRequest.reviewThreads(first: 50, after: $cursor)` をページごとに読む(最初のページは `cursor` を渡さない。`$cursor: String` は null を許す。owner・name・cursor は `-f` で文字列のまま渡す。`-F` は値を数や真偽に変えるので、`2048` や `true` という名前のリポジトリで断られる)。PR の `author.login` も同じ問い合わせで取る(自分の PR の見分け)。スレッドの中のコメントは `comments(first: 100)` まで(100 を超えるスレッドは先頭の 100 件だけ出し、標準エラーに出す)。`viewer.login` も同じ問い合わせで取る(自分のコメントの見分け)。
- `reviewThreads` には、閲覧者自身の送っていない(`PENDING` のレビューの)コメントも入る。コメントの `state` が `PENDING` のものは送り済みと分け、年表・一覧・数・`Resolve` に出さない。根が `PENDING` のスレッドはまるごと外す(返信だけが `PENDING` なら、その返信だけを外す)。コメントの無い `PENDING` のレビュー(GitHub の画面で始めてコメントを消したもの)は `reviewThreads` に出ないので、同じ問い合わせで `pullRequest.reviews(states: PENDING, first: 1)`(閲覧者自身のものだけが返る)も読む。どちらかがあれば帯 `Pending review on GitHub` を出す(送る前から知らせ、`Send` を止める)。① ② の問い合わせにはまだ `state`・`reviews(states: PENDING)`・PR の `author.login` が無いので、③ で足す。(段 6 で、自分の `PENDING` のコメントも `Pending` の札で出す形に替える。9b の 1)
- 読む時:PR を開いたとき・読み込み直したとき・送ったあと・`Resolve` のあと(段 6 で編集・削除のあと(9b の 3・4)と自動の読み直し(9b の 5〜7)を足す)。背景のスレッドで読み、画面を止めない。失敗したら、帯 `Comments unavailable` を出してコメントなしで進む(読み直しの失敗では、前に読んだスレッドを保つ)(印や差分は使える)。
- アプリは読んだコメントを保存しない(毎回読む)。下書きだけを保存する。

### 8. 下書きの保存

- `$XDG_STATE_HOME/hunk-review/drafts/<host>/<owner>/<repo>/pr-<番号>.json`。一時ファイルに書いて名前を替える(印と同じ)。
- 中身:

```json
{
  "version": 1,
  "pr": { "host": "github.com", "owner": "o", "repo": "r", "number": 58 },
  "drafts": [
    { "id": "d-…", "commit": "3f9c2e1…", "path": "app/models/a.rb",
      "side": "RIGHT", "line": 22, "startSide": "RIGHT", "startLine": 20,
      "body": "日本語のコメント", "createdAt": "2026-12-04T10:00:00Z" },
    { "id": "d-…", "replyTo": 123456789, "body": "返信", "createdAt": "…" }
  ],
  "review": { "body": "まとめ" }
}
```

- 返信は `replyTo`(スレッドの最初のコメントの `fullDatabaseId`。段 6 で宛先の決まりを替える。9b の 4)と `body` だけを持つ。`review` は送る途中で止まったときのまとめ(無ければ省く)。`id` はアプリが作る(時刻と乱数)。印と同じく、読み手が知らない項目は `#[serde(flatten)]` で保ち、書き戻しでも落とさない。
- 下書きは同じ PR を開いている 1 つの窓だけが書く(段 4 の `pr-<番号>.lock` を握っているあいだ)。
- 閉じた PR の掃除(30 日)で、下書きのファイルも消す。

### 9. core の口

段 4b で置いた比べの部品(`Review::diff_from`)と、ここで足すもの(② の PR で `Review::diff_from_paths(from_path, to_path, from, attempted)` を足す)。`ReviewSink` は試験で偽の gh に替えるための口。

```rust
pub enum Side { Left, Right }
// start は 1 行だけのとき None
pub struct CommentAnchor { pub path: String, pub start: Option<(Side, u32)>, pub side: Side, pub end: u32 }
pub enum ReviewEvent { Comment, Approve, RequestChanges }
pub enum Draft {
    Comment { id: String, commit: String, anchor: CommentAnchor, body: String, created_at: String },
    Reply { id: String, reply_to: u64, body: String, created_at: String },
}
pub struct Thread {
    pub id: String,               // GraphQL の node id(resolve に使う)
    pub path: String,
    pub anchor: Option<CommentAnchor>, // FILE のスレッドは None
    pub commit: Option<String>,   // C(originalCommit)。取れなければ None
    pub resolved: bool,
    pub can_resolve: bool,        // viewerCanResolve
    pub can_unresolve: bool,      // viewerCanUnresolve
    pub comments: Vec<Comment>,   // 最初が根、あとは返信(時刻の順)。段 6 で根の代わりと PENDING を足す(9b の 1・4)
}
pub trait ReviewSink {
    fn threads(&self, pr: &PrRef) -> anyhow::Result<Threads>; // viewer と Vec<Thread>(PR の author と自分の PENDING の有無は ③ で足す)
    fn preflight(&self, pr: &PrRef) -> anyhow::Result<Preflight>; // 送る直前の headRefOid と自分の PENDING のレビューの有無(③)
    fn submit(&self, pr: &PrRef, commit: &str, event: ReviewEvent, body: &str, comments: &[NewComment]) -> anyhow::Result<()>; // Draft::Comment の中身だけ
    fn reply(&self, pr: &PrRef, reply_to: u64, body: &str) -> anyhow::Result<()>;
    fn resolve(&self, pr: &PrRef, thread_id: &str, resolved: bool) -> anyhow::Result<bool>;
}
```

- `Preflight`・`NewComment` の形と、下書きの JSON のばらの付け先(`side`・`line`・`startSide`・`startLine`)と `CommentAnchor` の写し方は ③ で決める。
- `comments::read(sink, pr, review, attempted)`・`parse_page`:読む(偽の gh に替えられる)。`retain_commits`:C を ref に残す(9 の 6)。
- `comments::place(threads, timeline, review, base, columns)`:スレッドごとに、年表の行(C の行・`Kept`・`Commented version unavailable`)と、表示中の欄ごとに描けるか(blob の比べ)を返す。
- `comments::place_with_anchors`:置き場所を比べの欄と分けて控える形で、`AnchorBlobs`(`column_matches` で比べの欄に合うかを引く)も返す(② の PR で足す)。
- `comments::since(thread, timeline, review, base)`:書いた版 → T の断面に要るもの(`Since` の `anchor_version`・`target_path`・`commits`・`status`(`LinesChanged`・`Untouched`・`CheckByComparing`)・`fallback`・`original_missing`)。
- `comments::fallback_rows(thread, t_text)`:`diffHunk` の断片と、右に並べる位置。
- `drafts::Drafts`:下書きのファイルの読み書きと、`commit` ごとのまとめ。

### 10. キーと文言

- キー:`a` で選んだ行(またはキャレットの行)にコメントを書き始める。`o` で `buried` の断面を開く(いまのファイルの解決していない `buried` を、断面を閉じて押し直すたびに順に巡る。9 の 4)。`⌘Enter`(linux は `Ctrl+Enter`)で `Add to draft`、`Esc` で `Cancel`。`Tab`・`Shift+Tab` で、見えている hunk の溝のチェックボックスと `+` と、差分の中のスレッドのボタンを順に渡る(段 4 で空けておいた `Tab` をここで効かせる)。渡ったボタンは `Enter` で押す。`Space` はいつも段 4 の「見た」のまま(ボタンにフォーカスがあっても渡さない。`Resolve` のあとの `Space` で `Unresolve` を書き込まないため)。`c` は段 4b の `Compare from` のまま。
- 文言(英語の元。`en.json` に足し、`ja.json` に訳す。数で形の変わるものは `.one`・`.other` に分け、その数の引数は `{n}`(分けないものは `{count}`)。実装のキーが正):`Comment`・`Discard`・`Draft`・`Kept`(段 4b のキー `review.version_kept`)・`+N`(決まった形でキーにしない)・`Later commits were force-pushed · compare with the nearest lines on the right`・`{count} can't be sent`・`New commits were pushed · reload`・`Reply`・`Resolve`・`Unresolve`・`Resolved`・`Add to draft`・`Cancel`・`Discard?`・`Draft {count}`・`Send`・`Send {count}`・`Edit`・`Delete`・`buried`・`{count} buried · open`・`Thread(s) ({n})`・`{count} resolved · hidden`・`{resolved}/{n} thread(s) resolved`・`{n} thread(s)`(年表の列)・`Since comment`・`Back to timeline`・`{sha} {message} — changed these lines →`・`Lines changed`・`Untouched`・`Commented version unavailable`・`Check by comparing`・`Can't comment here`・`file`(一覧の `FILE` のスレッド)・`Send review`・`Send failed`・`Resolve failed`・`Unresolve failed`・`Pending review on GitHub`・`Comments unavailable`・`Approve`・`Request changes`・`Summary`・`Request changes needs a summary`・`Not available on your own pull request`・`Reviews {sha} (latest)`・`Reviews {sha}`。日本語の例:`コメント`・`返信`・`解決`・`解決を外す`・`下書きへ`・`取消`・`下書き 1`・`送る`・`埋もれ`・`行が変わった`・`手つかず`・`書いた版なし`・`比べて確かめる`。訳は ja.json の決まり(短く、カタカナ語は訳さない)で、PR で決める。

### 11. lievre に足すもの(段 5)

lievre の GPUI 版に足して、hunk-review の固定(`rev`)を上げる。

| # | 部品 | 中身 |
|---|---|---|
| L12 | 文を書く欄(Textarea) | 複数行の入力。gpui の `EntityInputHandler` で IME を受ける(変換中の下線・確定・候補の窓の位置)。折り返し、キャレット・選択・コピー・貼り付け・取り消し(⌘Z)、`⌘Enter`(linux は `Ctrl+Enter`)・`Esc` のイベント、空のときの薄い字(placeholder)、読み上げの名前。高さは中身に合わせて伸び、上限で中をスクロールする |
| L13 | 差分の段(DiffBlock) | UnifiedDiff・SplitDiff の行のあとに、高さを持つ段を差し込む口。段は行の並びの一部としてスクロールし、中身はアプリが渡す要素。左右では、どちらの欄の下に置くか(反対の欄は地だけ)を選べる。段の高さはアプリが測って渡す(中身が変わったら渡し直す) |
| L2 の直し | 溝の `+` | `+` を押したときのイベント(`Comment { hunk }`)を足す。読み上げの名前を、いまの決め打ちの `コメント` から、アプリが渡す文言に替える(文言の機構に合わせる) |

- 段は lievre #100 で、`uniform_list` に「行の高さの倍数の空の行」として並べ、中身を `UniformListDecoration` の層(`BlockLayer`)に重ねて描く形で入った。高さは行の倍数に切り上げる(段の下に少し余白が出る)。

### 12. 段 5 で決めないこと

- 送ったコメントの編集・削除(段 6。「9b」)。
- 絵文字の反応、提案(` ```suggestion `)の当て方。本文は字のまま送り、描くときは MarkdownText の範囲で出す。
- コメントの通知(段 6 でも入れない)。他の人の新しいコメントを自動で読み直すことは段 6(「9b」)。

### 段 5 の PR の分け方

同じファイルを触らない単位に分ける。順番は ① ∥ ⓛ → docs → ② → ③ → ④(① は #23、ⓛ は lievre #99・#100 で入った)。

- **docs**:この節と、段 4b の未決の行を答えで置き換える(この PR)。
- **ⓛ lievre**(別のリポジトリ):L12 Textarea・L13 段・L2 の `+` のイベントと読み上げの名前。lievre の側で PR にし、マージしたら hunk-review の固定を上げる(固定の上げは ② に入れる)。
- **① core:読む・置く・残す**:`comments.rs`(gh の GraphQL の読み、スレッドの形、`place`・`since`・`fallback_rows`)、`refs/hunk-review/comments/` の ref と取得(`repo.rs`)、閉じた PR の掃除に足す(`cleanup.rs`)。偽の gh と本物の git(push・`push -f`・rebase で外れた C、取れない C、LEFT のスレッド、ファイルのコメント)で試す。
- **② app:見せる**:年表のコメント列・`Threads` の群・差分の中のスレッド(L13)・`buried` のピル・書いた版 → T の断面と fallback・`Resolve`(core の `ReviewSink::resolve` を含む)・`o`。lievre の固定の上げもここ。`--capture` で before/after。
- **③ core+app:書いて送る**:`drafts.rs`(下書きの保存)と閉じた PR の掃除の候補に下書きのファイルを足す(`cleanup.rs`)、`ReviewSink` の送る・返信の gh の呼び出しと、問い合わせの `databaseId` → `fullDatabaseId`(`replyTo` も)・`state`・`reviews(states: PENDING)`・PR の `author.login` と、送る前の `headRefOid` の読み直し(core)、`+`・`a`・選択の範囲・Textarea・`Draft N`・`Send`(`Comment`・`Approve`・`Request changes` の切り替えとまとめの本文)・`Reply`・`Tab` の渡り(app)。② と同じ app のファイルを触るので、② のマージのあとの main から切る。
- **④ 確かめ**:自分のリポジトリの PR に、日本語のコメントを送り、`Resolve` まで流す(外向きの操作なので、流す前に束ね役の OK を取る)。`Approve`・`Request changes` は自分の PR では GitHub が受けないので、自分の PR では押せないことを確かめ、本物に流すのは別のアカウントの PR を使えるときだけ(これも流す前に OK を取る)。直しが要れば PR にする。

## 9b. コメントの編集・削除と読み直し(段 6)

段 5 で決めないこととした、送ったコメントの編集・削除と、他の人の新しいコメントの読み直しを入れる。あわせて、コメントの見える・見えないを GitHub の扱いにそろえる。ユーザーの決め(2026-12-06)に沿う。suggestion(` ```suggestion `)の取り込みは段 6 に入れない。

**ユーザーの答え(2026-12-06)**

- コメントの見える・見えないは、基本的に GitHub と同じにする:解決済みのスレッドは畳む(開けば読める)、行が変わったコメントは印を付けて残す、隠された(minimize)コメントは理由を出して畳む、送っていない(`PENDING` の)レビューは書いた本人にだけ見せる、削除したものは出さない。
- 編集・削除を出すかは GitHub と同じく `viewerCanUpdate`・`viewerCanDelete` で決める(管理者は他の人のコメントも編集・削除できる)。
- 返信のある根のコメントも消せる(GitHub と同じ)。
- 読み直しの既定は 3 分おき。窓が後ろにあるあいだは止める。head の動きの知らせも入れる。帯が出ているときだけ `r` で `Reload` を押せる。

**画面の決め(ユーザー確定 2026-12-07)**

モックの「Stage 6」の段 4 枚(Stage6States・Stage6Edit・Stage6Delete・Stage6Refresh。段 4b と同じモックの artifact)をそのまま採る。

- 編集・削除の口:見出し `<login> · 時刻` の右に、リンクの見た目の小さい `Edit`・`Delete`(`Delete` は危険色)(Stage6States。9b の 2)。
- 見せ方:`edited`、GitHub と同じ `Outdated` の札、`Hidden · <理由> · <書いた人>` の 1 行に畳んで `Show` で開く、自分の送っていないコメントは薄く `Pending` の札(Stage6States。9b の 1)。
- 編集:本文の位置で Textarea に替わる(Stage6Edit。9b の 3)。
- 削除:そのコメントの直下に確かめの段が開く(Stage6Delete。9b の 4)。
- 読み直しの帯:ヘッダーの下。新しいコメントと push の 2 本を縦に並べ、`Reload` 1 回で両方当てる(Stage6Refresh。9b の 7)。
- `Outdated` の語は GitHub と同じく head 基準(`isOutdated`)に使う。年表のタスク(#32)の決めとも揃えた(#32 は年表の吹き出しの中身を「段 4b の画面と印のかたち」の 2 に書き、GitHub にそろえる形は ②a が決める)。

### 1. 見せ方を GitHub にそろえる

一覧(`Hunks at <T>` の `Threads (N)` の群)とスレッドの段を対象にし、年表のコメント列の吹き出しには 2〜4 だけを ②a で当てる(解決済みは段 4b の年表の描き方のまま)(#32 で年表を描き直したあと。「段 4b の画面と印のかたち」の 2)。

1. **解決済み**:スレッドの段は段 5 のとおり 1 行に畳み、押すと開く。一覧の `N resolved · hidden` を押すと(開いているあいだは `N resolved · shown`)、解決済みのスレッドを、解決していないものの下に薄く並べる(もう一度押すと畳む。開いた並びの行も押せば、その行へ送るか断面を開く)。
2. **`Outdated`**:`isOutdated`(GitHub がいまの head に写したとき、行が変わったか)を読み、一覧の行とスレッドの段の見出しに `Outdated` の札を付ける(GitHub と同じ語と意味)。印は head が基準で、表示中の T にかかわらず同じ。段 5 の `buried`(表示中の欄に描けるか)と断面の `Lines changed`・`Untouched` はそのまま残す(T ごとの描ける・描けないは、GitHub に無い年表のために要る)。
3. **隠されたコメント**:`isMinimized`・`minimizedReason` を読む。スレッドの段では、そのコメントを 1 行に畳み(`Hidden · {reason} · {login}` と `Show`。`Show` で開く。`minimizedReason` が null なら `Hidden · {login}`。`{login}` は、書いた人が無いか `ghost` なら段 5 の `comments.ghost` の文言)、一覧の行は根が隠されていれば同じ印を付ける。理由は GitHub の値(`spam`・`abuse`・`off-topic`・`outdated`・`duplicate`・`resolved`)ごとにキーを持ち、大文字・小文字と `_`・`-` の違いを見ずに当てる(`OFF_TOPIC` も `off-topic` に当てる)。知らない値はそのまま出す。実際に返る値は ④ で確かめる。
4. **送っていない(`PENDING`)のコメント**:段 5 は自分の `PENDING` のコメントをまるごと外していたが、これを外さず、`Pending` の札を付けて薄く出す。`Reply`・`Resolve`・`Edit`・`Delete` は出さない(GitHub の画面で送るか消す)。進みの数(`{resolved}/{n} thread(s) resolved`)・`Threads (N)`(`Threads (N)` の行には、根が `PENDING` のスレッドを `· {count} pending` と別に数えて添える)・`buried` の数・スレッドの返信の数(`+N`)には数えない(根が `PENDING` で描けないスレッドは、ピル `N buried · open` にも `o` の巡りにも入れない。一覧から開く)。スレッドごとの項目(最初の行の頭、書いた人、時刻、`diffHunk`、断面の比べ)は、根(根の無いスレッドでは根の代わり)から取る。そのために ① で `parse_page` が根か根の代わりを並びの先頭に置く(`PENDING` の返信が根より古くても先頭にしない)。根が `PENDING` のスレッドも、同じ印で出す(描ける場所の決め方は送り済みのスレッドと同じ)。帯 `Pending review on GitHub` と `Send` を止める決まりは段 5 のまま。`reviewThreads` は閲覧者自身の `PENDING` しか返さないので、他の人の `PENDING` は出ない(GitHub と同じ)。
5. **削除したもの**:GitHub の API が返さないので出さない(段 5 と同じ)。消されたコメントに宛てた返信の下書きは、段 5 の「行き場の無い返信」として送れない一覧に回る。
6. 段 6 で直さない差(記録だけ):1 つのスレッドの 101 件目より後のコメントは出さない(段 5 のまま。標準エラーに出す)。リアクションは出さない。レビューのまとめの本文は出さない(下の 2)。

### 2. 編集・削除の範囲と口

- 対象は行のコメントと返信(`PullRequestReviewComment`)だけ。レビューのまとめの本文(reviews の `body`)は、アプリが画面に出していないので、段 6 では編集しない(GitHub の画面で行う)。
- 口を出すかは、コメントごとの `viewerCanUpdate`(`Edit`)・`viewerCanDelete`(`Delete`)で決める(GitHub と同じ。管理者なら他の人のコメントにも出る)。`PENDING` のコメントと、数の id(`fullDatabaseId`)が取れなかったコメントには出さない(REST の PATCH・DELETE に id が要るため)。
- 置き場(Stage6States):スレッドの段の、コメントの見出し(`<login> · 時刻`)の右に、リンクの見た目の小さい `Edit`・`Delete`(`Delete` は危険色)をいつも出す。マウスを重ねたときだけ出す形にはしない(キーボードと読み上げのため)。メニュー(`…`)にもまとめない(lievre にメニューの部品が無い)。
- キー:専用のキーは置かない(コメントにはキャレットが無い)。段 5 の `Tab` の渡りに `Edit`・`Delete` を入れ、`Enter` で押す。
- 編集したコメントは、時刻の横に `edited` を出す(`lastEditedAt` が入っているとき)。

### 3. 編集:その場で送る

- 下書きを通さず、その場で送る(編集はレビューを作らないので、まとめて送る理由が無い。GitHub の画面もその場で送る)。`Send` の確かめは挟まない。
- 書く欄(Stage6Edit):そのコメントの本文の位置が、本文を入れた Textarea(下書きの `Edit` と同じ部品)に替わる。見出しに `· Editing` を足す。欄の下に `Saved straight to GitHub. Not a draft.` と、`Cancel`(`Esc`)・`Save`(`⌘Enter`。linux は `Ctrl+Enter`)。変えたまま `Esc` を押すか、別の欄を開く・T を替える・再読込するときは、段 5 の `Discard?` の代わりに `Discard changes?`(`Keep editing`・`Discard`)を出す。もう一度の `Esc` は `Keep editing`(段 5 の下書きの欄の `Discard?` ではもう一度の `Esc` で捨てるが、編集の欄は GitHub の本文を書き換える欄なので、`Esc` の重ね押しで書きかけを捨てない側にわざと寄せる)。変えたかは、行の終わり(`\r\n`・`\n`)の違いを見ずに比べる(`Save` で送る本文は欄の字のまま)。
- 段 5 の書く欄の決まりをそのまま当てる:書く欄は 1 つの窓に 1 つだけ。書きかけがあるあいだに別の欄を開く・T を替える・再読込するなどのときは確かめを挟む(編集の欄では `Discard changes?`)。変えていなければ `Cancel` で確かめずに閉じる。変えていないか空のあいだは `Save`(`⌘Enter`)を押せない(行の終わりの違いは見ない)。
- 送る:`gh api --hostname <host> -X PATCH repos/<owner>/<repo>/pulls/comments/<fullDatabaseId> --input -`(本文 `{"body": …}` は標準入力で)。送っているあいだは `Save` も `Cancel` も押せず、別の欄も開けず、T を替える・PR を読み込み直す・窓を閉じるも、答えが返るまで待たせる(失敗の帯と書きかけを、その欄に残すため)。削除を送っているあいだも同じで、確かめの段の `Cancel`・`Esc` も効かない。
- 通ったら欄を閉じ、コメントを読み直す(読み直しが通るまでは、送った本文をその場に出す。読み直しが失敗しても前の本文に戻さず、次に通った読みで置き換える)。
- 失敗したら欄の下に帯 `Edit failed`(理由と `Retry`)を出し、欄と書きかけを残す(`Retry` か `Save` でもう一度送れる)。ただし、時間切れなどで通ったか分からないとき(4xx で断られたときは除く)は、そのコメントを id で直接読んで確かめる(`GET repos/<owner>/<repo>/pulls/comments/<fullDatabaseId>`。コメントの一覧の読みの欠けや、スレッドの 100 件の切れに左右されない)。本文が送った本文と同じ(行の終わりの違いだけを見ない。`Save` を押せるかの比べと同じ)なら、通ったものと扱って欄を閉じる。違えば `Edit failed` を出す。404 ならコメントが消えているので、欄を固定の面に移して `Comment was deleted` を出す(9b の 7)。GET そのものが失敗した(ネットワーク・5xx・時間切れなど)ときは、失敗と言い切らず、欄の下に `Couldn't confirm the edit`(`Retry` と `Cancel`)を出し、欄と書きかけを残す(ユーザーの答え 2026-12-08)。断られた(4xx)ときも、時間切れなどで通ったか分からないときも、コメントを読み直す(`Resolve` と同じ)。同じ本文を 2 回送っても、新しいコメントが増えることは無い(ただし、そのあいだに他で編集されていれば上書きする。下の決まりのとおり)。
- 編集しているコメントが、他の窓や GitHub の画面で消されていたら、欄は残し、`Save` が断られた(404)ときに `Edit failed` を出す。その読み直しは自分の操作のあとの読みとしてすぐ当て、コメントが無ければ `Edit failed`・`Retry` を `Comment was deleted` に替えて欄を固定の面に移す(9b の 7)。GitHub の PATCH には先に読んだ版との突き合わせが無いので、他で編集されていても上書きする。

### 4. 削除:その場で 2 段に確かめる

- 確かめ(Stage6Delete):`Delete` を押すと、そのコメントの直下に確かめの段が開く。確かめの文と `This can't be undone.`、`Cancel`(`Esc`)・`Delete`(危険色)。フォーカスは `Cancel` に移る(`Enter` を 2 度押しただけで消さないため。確かめの `Delete` に最初からフォーカスを置かない)。確かめの文は、自分のコメントなら `Delete comment?`、他の人のコメント(管理者のとき)なら `Delete {login}'s comment?`(取り消せず、他の人の記録を消すことになるので、誰のものかを出す)。自分のものかは `author.login` と `viewer.login` を大文字・小文字を見ずに比べる。`author` が無いか `ghost`(消されたアカウント。大文字・小文字を見ない)のときは、名前の代わりに `Delete another user's comment?`(自分のものでないことは出す)。`Esc` で確かめをやめる(確かめの段が開いているあいだの `Esc` は、画面の `Escape` には渡さない)。
- 送る:`gh api --hostname <host> -X DELETE repos/<owner>/<repo>/pulls/comments/<fullDatabaseId>`。通ったらコメントを読み直す。
- 失敗したら(通ったか分からない失敗や、DELETE が 404 を返したとき)、そのコメントを id で直接読んで確かめる(`GET repos/<owner>/<repo>/pulls/comments/<fullDatabaseId>`。返信も同じ口)(ユーザーの答え 2026-12-08:コメントの一覧から推し量らず、対象を直接読む)。GET が 404 なら通ったものと扱い、帯を出さず、コメントを画面から外して読み直す。GET が 200 なら残っているので、同じ確かめの段に `Delete failed` を出す(コメントは画面に残す)。GET そのものが失敗した(ネットワーク・5xx・時間切れなど)ときは、失敗と言い切らず、確かめの段に `Couldn't confirm the delete`(`Retry` と `Cancel`)を出す。どれの場合も、コメントの一覧の読みは画面に当て、`Send` は止めない。一覧の読みの欠け(`Threads::complete`)や、スレッドの 100 件の切れ(`Thread::truncated`)には左右されない(DELETE の 404 は書き込み権の無いトークンにも返るので、それだけで通ったと決めないが、読む権のある同じトークンでの GET の 404 は、コメントが無いことを表す)。
- 返信のある根のコメントも消せる(GitHub と同じ)。根の無いスレッド(返信だけが返る。`replyTo` の無い(`is_reply` が偽の)コメントが `PENDING` を含めて 1 つも無いスレッド。根が消えて、返信が `replyTo` を持ったままの形。`replyTo` の無いコメントが 2 つ以上あるスレッドは、根が消えて返信の `replyTo` が null になった形とも、昔の PR の、返信の印の無いコメントをまとめたスレッドとも見分けられないので、段 5 と同じく最初のものを根とする(返信が断られたときの決まりで扱う。下)。このスレッドに null のコメントの節が無いときだけ判定し、あれば `Thread::rootless` を `Unknown` にして、app が前の判定を引き継ぐ。`Unknown` のスレッドでも、core は `PENDING` でない一番古いコメントを並びの先頭に置く(根が残っていれば根がいちばん古いので、根の有無にかかわらず先頭が正しい)。根を消したあとに返信の `replyTo` が残るか null になるかは ④ で確かめる)は、残ったうちの `PENDING` でない一番古いコメントを根の代わりにし(残りが全部 `PENDING` のときだけ、根が `PENDING` のスレッドとして扱う)、書いた版(C)・アンカー・年表の点はそのコメントから取る(返信も根と同じ位置と `originalCommit` を持つと見込む。push のあとに書いた返信でも同じかは ④ で確かめ、違えば根の無いスレッドはいつも `buried` にする)。消えた根に宛てた返信の下書きは、段 5 の「行き場の無い返信」として送れない一覧に回す(付け替えない)。消したあとのスレッドの見え方と、残った返信に宛てた返信が通るかは ④ で確かめる。返信の宛先は、スレッドのうち `PENDING` でなく `fullDatabaseId` のある最初のコメントで、返信でないもの(`replyTo` が無い)にする(REST の replies は返信への返信を受けない)(段 5 は最初のコメントだった。`PENDING` を出すようになると、それが自分の送っていない返信になりうる)。そういうコメントが無いか、スレッドが根の無いスレッドか、`viewerCanReply`(`can_reply`。段 5 のまま)が偽なら `Reply` を出さない。返信が 1 つだけ残り、その `replyTo` が null になったスレッドは、ふつうの根と見分けられない。そのスレッドへの返信が断られた(404・422)ら、読み直しが欠けなく通ったうえで、宛先のコメントが無くなったか、返信になったか、`replyTo` の無いコメントが 2 つ以上あるスレッドで宛先が `replyTo` の無いまま残っている(GitHub が返信への返信として断った形)とき、その窓のあいだはそのスレッドの `Reply` を出さず、下書きは送れない一覧に回す(`Send failed` は 1 度出す)。読み直しが欠けていて決められなければ、段 5 のとおり下書きを残して `Send failed` を出す(根の無いスレッドでは、宛先にできるコメントが無い。残った返信への返信が通ると ④ で分かれば、後の段で宛先を足す)。
- 書く欄の決まりとの関係:削除の確かめは書く欄ではないので、`Discard?` の対象にしない。編集の欄を開いているコメントには `Delete` を出さず、削除の確かめを開いているコメントには `Edit` を出さない。削除の確かめは、T を替える・PR を読み込み直す・別の欄を開く・窓を閉じるときに閉じる(確かめたときと違う画面で消さないため)。

### 5. 読み直し:見分け方

段 5 の読みは GraphQL で、ETag(`If-None-Match`)は REST の GET にしか効かない。そこで 2 つの層に分ける。

- **時刻での確かめ**:REST の `GET repos/<owner>/<repo>/pulls/<番号>`(head の動き)と `GET repos/<owner>/<repo>/pulls/<番号>/comments?per_page=100&page=<k>`(知っているページと、その次の 1 ページ)を、ページごとに前に受けた ETag を付けて読む(`gh api --hostname <host> -i -H 'If-None-Match: <etag>' …`)。GraphQL の読み(段 5 の読みを背景で 1 回)を流すのは、知っているページのどれかが 200 か、のぞくページが中身のある 200 のときと、15 分の決まった読み(下)のときだけ。読んだ結果は、いま画面に出ている結果と比べる(下の 7)。それ以外(コメントのページが全部 304)は何もしない。
  - gh は 304 を、終わりのコード 1 と標準エラー `gh: HTTP 304` で返す(読むだけの gh で確かめた)。`-i` の出力の最初の行の状態の数(例:`HTTP/2.0 304 Not Modified`。`HTTP/1.1` などの版の違いは見ない)で 304 と見分け、ほかの失敗と混ぜない。ETag は `-i` の出力の `Etag:` の行から取る。
  - ETag は窓の中のメモリにだけ持ち、保存しない(開き直したら最初は 200 で読む)。304 は GitHub のレート制限に数えられない。
  - REST の 200 のうち GraphQL の読みを呼ぶのはコメントのページの 200 だけで、`pulls/<番号>` の 200(PR のほかの項目やリポジトリの数でも変わる)は head を控え直すだけにする(15 分の決まった読みは別。下)。
  - 持っている結果を捨てたとき(下の 7)と、`Comments unavailable` を出しているあいだは、コメントのページの ETag を捨てる(知っているページの数は捨てない)(次の回は 200 を受けて GraphQL で読む。304 のまま変化を取り逃がさないため)。
  - 200 で受けた新しい ETag は、すぐ控えを替えず、それが呼んだ GraphQL の読みが欠けなく(`complete`)通ってから替える。欠けのある読みでは控えを替えない(次の回も 200 を受けて読み直す)。欠けのある読みが 3 回続いたら、控えを替え、知っているページの数の増減も当てて、標準エラーに 1 回出す(いつも欠ける PR で、毎回読み直しになるのを避ける)。読みが失敗・時間切れなら新しい ETag は捨て、次の回も前の ETag で 200 を受けて読み直す(新しい ETag だけ控えると、次から 304 になり、変化を知らせないままになるため)。
  - 隠す(minimize)と `Resolve` は REST のコメントの一覧に出ないので、ETag は変わらない。そこで、窓に戻ったときの GraphQL の読みのほか、前の GraphQL の読みから 15 分(固定。`refresh_minutes` が 15 より大きければ `refresh_minutes`)たった確かめでは、ETag が全部 304 でも GraphQL で読む(回数でなく時間で決める。飛ばした回があっても遅れない)(窓を前に出したままでも、他の人の `Resolve` と隠すを 15 分のうちに拾う)。
  - ETag はページごとに持つ。304 には本文も `Link` も無いことがあるので、ページの数は `Link` で知らない。読むのは「前に中身があったページ」(知っているページ)と、その次の 1 ページ(のぞくページ)だけ。のぞくページが空の `[]` の 200 なら変わっていない(ETag を捨てたあとと、まだ当てた読みが無いときは除く。GraphQL は呼ばず、その ETag はすぐ控えるが、知っているページには入れない)。のぞくページに中身があれば変わったと扱い、知っているページを 1 つ増やす。のぞくページの 304 は、前の答えのまま(中身があったなら知っているページに入っているはず)として扱う。知っているページが空になったら(削除で減った)変わったと扱い、GraphQL の読みが通ってから知っているページから外す(ETag と同じく、読みが失敗したら数も前のまま)。`--paginate` は使わない(1 つの `If-None-Match` を全ページに付けることになり、2 ページ目から毎回 200 になる)。
  - `pulls/<番号>` の 200 からは head の oid を取り、ETag と並べて控える(304 のときは控えた head を使う)。`pulls/<番号>` の ETag と head は、コメントの GraphQL の読みを待たずに 200 を受けたときに控え、head が動いていればすぐ head の帯を出す(コメントの読みの失敗で head の知らせを遅らせない)。上の「読みが通ってから替える」はコメントのページの ETag にだけ当てる。
- **窓に戻ったとき**:ETag を使わず、GraphQL で読む。REST のコメントの一覧には resolve の状態が無く、他の人の `Resolve` は ETag では見つけられないので、回数の少ない「窓に戻ったとき」でそれを拾う。あわせて `pulls/<番号>` だけを読んで head の動きを見る(ETag は付けてよい)。コメントのページは読まず、その ETag にも触らない(GraphQL の読みと並べて読むと、どちらが新しいかが決まらないため)。
- core の口:`ReviewSink` に、ETag 付きの確かめを足す。結果の形は 9b の 8(`Changed`)。時刻での確かめに使う。窓に戻ったときの head の読みは、`pulls/<番号>` だけを読む別の口(`head`)にする。

### 6. 読み直し:間隔・止める時・時間切れ

```toml
[comments]
refresh_minutes = 3   # 自動の読み直しの間隔(分。0〜1440 の整数)。0 で止める。範囲の外は設定の読み込みで断る
```

- 時刻での確かめは、窓が前に出ている(active)あいだだけ動かす。後ろにあるあいだは止める。GPUI の `observe_window_activation` で受ける。
- 窓に戻ったときは、前の GraphQL の読み(窓に戻ったとき・時刻での確かめで変わっていたとき・15 分の決まった読み・自分の操作のあと・開いたとき)から 30 秒たっていれば読む(すぐ戻ったときに読み直さない)。ETag の確かめだけの回は数えない(`Resolve` と隠すを見られないため)。`refresh_minutes = 0` なら、窓に戻ったときも読まない(head の読みもしないので、head の帯も出ない)。
- 1 回の確かめは、REST の `pulls/<番号>` と、9b の 5 の知っているページとのぞくページ(コメントが 1〜100 件なら 1 ページ目と 2 ページ目の 2 本、0 件なら 1 ページ目だけ。知っているページの数は、9b の 5 のとおり REST のページの中身から控える(GraphQL の数からは決めない。数がずれてのぞくページが毎回埋まるのを避けるため)。控えが無いときは、空のページが出るまでページを順に読んで控えを作る。PR を開いたとき・PR ごと読み込み直したときは、段 5 の GraphQL の読みを待たせない(段 5 より表示を遅らせない)。控えは最初の確かめで作り、その回は変わったと扱って GraphQL も読む(開いたときの読みとのあいだの変化を取り逃がさないため)。控えの ETag は、その GraphQL の読みが通ってから控える(9b の 5 と同じ。PR ごと読み込み直すときは、前の控えと知っているページの数を捨ててから作り直す)。持っている結果を捨てたときや `Comments unavailable` のあいだに ETag を捨てたあとも、控えを作ったその回に GraphQL を読む)と、GraphQL の読み(上の 5 の決まりのときだけ)。時間切れは REST 1 本 15 秒。GraphQL の読み(段 5 の `threads()`。ページごとの 1 回の呼び出しに)と `Resolve`(段 5 の `resolve()`)にも 30 秒の時間切れを足す。編集・削除(`edit`・`delete`)も段 5 の送る口と同じ 30 秒で、時間切れは通ったか分からない失敗として扱い、読み直す(段 5 では時間切れが無く、`Resolve` が止まると読み直しがずっと飛ばされるため。`Resolve` の時間切れは、通ったか分からない失敗として段 5 の `Resolve failed` と読み直しに乗る)。
- 重ねて流さない。ほかの自動の読みが走っているあいだ・送っているあいだ・`Resolve` の途中・編集や削除を送っているあいだ・自分の操作のあとの読みが走っているあいだ・再読込のあいだは飛ばし、次の回に回す。自動の読みは段 5 の読み(`read_comments`)と別の task で動かし、段 5 の読みを取り消さない。自分の操作のあとの読みを始めるときは、走っている自動の読みを取り消す(取り消したのが窓に戻ったときの読みなら、借りとして控える)。窓に戻ったときの読みを飛ばしたら、「借り」として控え、止めていた操作が終わったときに、窓がまだ前にあれば流す(窓に戻ったときにしか流れない読みなので、飛ばしたままにしない)。後ろに回っていれば、次に窓に戻ったときに流す。借りを作ったあとに始めた GraphQL の読み(自分の操作のあとの読みなど)が通ったら、借りは消す。
- 自動の読み直しの失敗では帯を出さない(段 5 の `Comments unavailable` は出さず、前に読んだスレッドを保つ)。伏せ字を通したエラーの文を、同じ文なら 1 回だけ標準エラーに出す。続けて失敗したら間隔を倍にしていき(桁あふれしない計算で)、`refresh_minutes` と 15 分の大きいほうで頭打ちにする(設定の間隔より短くしない)。成功したら元の間隔に戻す。
- head の読み(時刻での確かめの `pulls/<番号>` と、窓に戻ったときの `head`)にも始めた順の番号を付け、控えた head より前に始めた読みの答えは捨てる。PR ごと読み込み直したときは、控えた head と `pulls/<番号>` の ETag を捨て、読み込み直す前に始めた head の読みの答えも捨てる。
- 読み(自動の読みも、段 5 の読みも)には、始めた順の番号を付ける。画面に当てた読みより前に始めた読みが後から返ったら、捨てる(自分の操作のあとの読みを、古い自動の読みで巻き戻さないため)。

### 7. 読み直し:当て方と帯

- 自動の読み直し(時刻・窓に戻ったとき)で読んだ結果は、すぐ画面に当てずに持っておき、帯を出す。ただし、まだどの読みも当てていない(開いたときの読みが失敗した)か、前の読みが失敗して段 5 の `Comments unavailable` を出しているときは、すぐ当てて `Comments unavailable` を消す(比べる相手が無く、`Send` も押せないままになるため)。帯の `Reload` を押したら、持っている結果を当てる(読み直さない)。押す前にもう一度読み直しが返ったら、持っている結果より後に始めた読みのときだけ、持つ結果をそれに替える。
- 自分の操作(送る・`Resolve`・編集・削除)のあとの読み直しは、段 5 と同じくすぐ当てる。その読みが通って当てたとき、持っている結果がその読みより前に始めた読みのものなら捨て、コメントの帯も消す(新しい読みで置き換わるため)。持っている結果のほうが後に始めた読みのものなら、捨てずに当てた結果と比べ直し、差が残れば帯を残す。その読みが失敗したら、持っている結果のうち、自分の操作が通るより後に始めた読みのものだけを残す(前に始めたものは、通った操作の前の中身なので捨て、帯も消す。`Reload` で通った編集や削除を画面の上で巻き戻さないため)。
- 当てた読み(自動の読みも、段 5 の開いたとき・再読込・自分の操作のあとの読みも)より前に始めた読みの、持っている結果は捨てる(PR ごと読み込み直したあとに、古い結果を `Reload` で当てないため)。
- 比べて差が、帯を出さない項目(`viewerCan…`・`edited`・アンカー・`Outdated`(push で変わるので、head の帯に任せる)など)だけの結果も、帯を出さずにそのまま当てる。
- 比べて差が `PENDING` のコメントだけで、下の比べ方で帯を出す変化(`pending_review` の変化、`PENDING` のコメントが消えた、`PENDING` から送り済みになった)を含まない結果は、帯を出さずにそのまま当てる(書く欄と位置は上の決まりで保つ)。
- 持っている結果を新しい結果で替えたり、帯を出さずに当てたりしたときは、帯を画面と新しい結果の比べで出し直し、帯を出す変化が残らなければ帯を消す。
- 自分の操作(送る・返信・`Resolve`・編集・削除)が通ったあと、その読み直しが失敗していたら、次に通った自動の読みはすぐ当てる(画面は通る前の中身のままで、比べると自分の操作が「変化」に見えるため)。そのとき、自分の操作の分(解決、編集した本文、消したコメント。送ったコメント・返信は id が分からないので、自分が書いたもの(`author` が `viewer`)で、通った操作より後に作られたものを新しいコメントに数えない。下の比べ方の「自分が GitHub の画面で書いたものも数える」の、この場合だけの例外。除くのは app の側で、`compare_threads` に渡す前に行う)を除いた差が残れば、当てたうえで帯を出す(`Reload` は当て済みなので、帯は知らせだけで、押すと消える)。削除が通って読み直しが失敗したあいだは、そのコメントを画面から外しておく(編集の本文と同じく、次に通った読みで置き換える)。外してスレッドにコメントが残らなければスレッドごと外し、根を外したなら根の無いスレッド(9b の 4)として扱う。
- 持っている結果で、編集の欄を開こうとするコメントの本文が画面と違う(他で編集された)か、そのコメントが無い(他で消された)ときは、`Edit` で開く前に持っている結果を当てる(古い本文のまま上書きしないため)。送る・`Resolve`・編集・削除を送っているあいだは、この当ても `Reload` と同じく行わず、`Edit` も押せない。
- head の動きは、コメントの読みと別に持つ。コメントの読みを当てても消さず、PR ごと読み込み直したときと、`pulls/<番号>` の head が読み込んだときの head に戻ったときにだけ消す(`pulls/<番号>` の ETag はすでに控えてあり、次から 304 になるため)。
- 欠けのある読み(`complete` が偽)では、いま画面にあって読んだ結果に無いスレッド・コメントを消えたと扱わない。比べでは無くなったものを変化に数えず、当てるときは前の結果のそれを残す(`Comment was deleted`・`comments.thread_removed` も出さない)。ただし、自分が通した削除のコメントは残さず、自分が通した編集の本文は前の結果の本文に戻さない(上の「自分の操作が通ったあと」と同じ)。100 件で切れたスレッド(`Thread::truncated`)は、そのスレッドのコメントの出入りを比べない(無くなったものを消えたと扱わず、初めて出たものも新しいコメントに数えない。先頭の 100 件がずれるため)。
- 比べ方:いま画面に出ている結果と、読んだ結果を比べる。コメントは GraphQL の node id(`Comment::id`)で突き合わせる。
  - いま出ていない id のコメントがあれば(返信も数える。`PENDING` は数えない。自分が GitHub の画面で書いたものも数える。例外は上の「自分の操作が通ったあと」)、帯 `{n} new comment(s)` と `Reload` のボタン(en は `one`・`other` に分ける)。いま `PENDING` の印で出ていて、読んだ結果で送り済みになったもの(GitHub の画面でレビューを送った)も新しいコメントとして数える。
  - 新しいコメントは無いが、本文・解決・隠す・コメントの数が変わったら、帯 `Comments updated` と `Reload` のボタン。
  - `PENDING` のコメントは、どの比べ(数・本文・ほかの項目)からも外す。数えるのは `PENDING` から送り済みに変わったものだけ(すでに `PENDING` のレビューがあるところへ、自分が GitHub の画面で `PENDING` を足しただけでは帯を出さない)。ただし、`pending_review`(自分の `PENDING` のレビューがあるか)が変わったときと、`PENDING` のコメントが消えた(GitHub の画面でレビューを捨てた)ときは `Comments updated` を出す(`Send` を止めている帯が外れるため)。
  - 変わっていなければ帯を出さない。
- 帯(Stage6Refresh):上のヘッダーの下に出す。
  - コメントの帯:情報の色。`{n} new comment(s)`(en は `one`・`other` に分ける)か `Comments updated` と、確かめた時刻、`Reload`(`r`)。
  - head の帯:`pulls/<番号>` の head が、読み込んだときの head と違えば出す。注意の色。`New commits were pushed` と `<旧の短い sha> → <新の短い sha>`、`Reload`(`r`)。
  - 両方あるときは縦に並べ、`Reload` 1 回で両方当てる。head が動いていれば PR ごと読み込み直す(いまの `Reload` と同じ。読み込み直せばコメントも読み直される)。コメントだけなら、持っている結果を当てる。
  - 閉じる `×` は置かない(当てるまで出したまま)。
- 帯の置き場は段 5 の知らせの行(`Pending review on GitHub`・`Send failed`・`Resolve failed` など)と分ける。`Edit failed` は編集の欄の下、`Delete failed` は確かめの段、`Comment was deleted`・`comments.thread_removed` は固定の面に移した欄の上に出す。`r` が押すのは読み直しの帯だけ。送る直前の確かめで止まったときの段 5 の知らせ `New commits were pushed · reload` は、読み直しの head の帯が出ているあいだは出さない(同じことを 2 度出さない)。
- 当てるとき(`Reload` まで画面は変えない)、段 5 の「コメントの読み直しで段を組み直すときは、欄と書きかけを保つ」をそのまま使う。head が動いて PR ごと読み込み直すときは、段 5 の再読込の決まり(書きかけがあれば、下書きの欄は `Discard?`、編集の欄は `Discard changes?`)に従う。開いている書く欄・下書き・選んでいる行・開いている断面を保つ。当てた結果で、開いている編集・返信の欄や削除の確かめのあるスレッドが解決済みに、コメントが隠された形になっても、そのスレッドとコメントは開いたままにする(畳むのは欄を閉じたあと)。当てた結果に無くなったものは次のようにする。編集の欄を開いていたコメントが消えていたら、欄を差分の下の固定の面(段 5 の `FILE` のスレッドと同じ面)に移し、帯 `Comment was deleted` を出す。`Save` は押せず、`Cancel` で閉じる(書きかけがあれば `Discard changes?`。書きかけを写して別の所に書き直せる)。削除の確かめを出していたコメントが消えていたか、本文・隠す状態が変わっていたら、確かめを閉じる(確かめたときと違う中身を消さないため)。開いている断面のスレッドが消えていたら、段 5 の `comments.thread_removed`(`This thread is no longer in the review`)の扱いのまま断面を閉じる(新しい文言は足さない)。返信の欄を開いていたスレッドが消えていたか、根が消えて返信の宛先が無くなっていたら、編集の欄と同じく固定の面に移し、帯(スレッドが消えたら段 5 の `comments.thread_removed`、根だけが消えたら `Comment was deleted`)を出して `Add to draft` を押せなくする(書きかけは写せる)。行の `+` の欄は行に付くので、スレッドが消えても変わらない。スクロールは、いま見えているいちばん上の差分の行が同じ高さに残るように合わせる(上にスレッドが足されても見ている行が動かない。`scroll_anchor.rs` の仕組みを使う)。
- キー:帯が出ているあいだだけ、`r` で `Reload` を押す(両方の帯を 1 回で当てる。帯が無いときの `r` は何もしない)。書く欄にフォーカスがあるあいだは効かない(段 4 の決めのとおり)。
- `Send` の確かめの段を開いているあいだも帯は出し、`Reload` で当てたら、確かめの段の送れる下書きの数(行き場の無い返信など)を当て直す。送る・`Resolve`・編集・削除を送っているあいだは、帯の `Reload` も `r` も押せない(送る前の中身を、送ったあとの画面に当てないため)。

### 8. core の口と文言

```rust
pub struct Comment {
    // 段 5 の項目に足す
    pub id: String,              // GraphQL の node id
    pub can_edit: bool,          // viewerCanUpdate
    pub can_delete: bool,        // viewerCanDelete
    pub edited: bool,            // lastEditedAt が入っている
    pub is_reply: bool,          // replyTo があったか(id が数に直せたかと別に持つ。9b の 4)
    pub minimized: bool,         // isMinimized
    pub minimized_reason: Option<String>, // minimizedReason(null もありうる。そのときは `Hidden · {login}`)
    pub pending: bool,           // state が PENDING
}
pub struct Threads {
    // 段 5 の項目に足す
    pub complete: bool,          // GraphQL の errors も、null のスレッド・コメントの節も、null の comments の接続も無く読めた
                                 // (ページをまたいで、すべてのページで欠けが無いときだけ真)
}
pub struct Thread {
    // 段 5 の項目に足す
    pub outdated: bool,          // isOutdated(head 基準。GitHub の Outdated と同じ)
    pub truncated: bool,         // comments.pageInfo.hasNextPage(100 件で切れた。9b の 7 の欠けのある読み)
    pub rootless: Rootless,      // 根の無いスレッドか(9b の 4)。Rooted(既定)・Rootless・Unknown(null のコメントの節があって決められない)
                                 // (Unknown は app が前の読みの値と、前に読んだ根の id を引き継ぐ(窓の中のメモリだけ)。
                                 //  前の値が無ければ Reply を出さない。返信の下書きは、このスレッドの宛先(9b の 4 の決まりで選んだもの)か
                                 //  引き継いだ根の id に宛先が合えば送れる。合わなければ段 5 と同じく送れない一覧に回す)
}
pub trait ReviewSink {
    // 段 5 の口に足す
    fn edit(&self, pr: &PrRef, comment: u64, body: &str) -> Result<(), SendError>;
    fn delete(&self, pr: &PrRef, comment: u64) -> Result<(), SendError>;
    // 通ったか分からない編集・削除の確かめ(9b の 3・4)。404 は Ok(None)、200 は Ok(Some(本文))
    fn comment(&self, pr: &PrRef, comment: u64) -> Result<Option<String>>;
    // 自分の PENDING のコメントに印を付けて返す(9b の 1 の 4)。`threads` は段 5 の形のまま
    fn threads_with_pending(&self, pr: &PrRef) -> Result<Threads>;
    // 時刻での確かめ(9b の 5)。head(pulls/<番号>)とコメントのページは別々に成否を返す
    // (コメントのページの失敗で head の知らせを落とさないため)
    fn changed(&self, pr: &PrRef, etags: &Etags) -> Changed;
    // 窓に戻ったときの head の読み(pulls/<番号> だけ。コメントのページは読まない)
    fn head(&self, pr: &PrRef, etag: Option<&str>) -> Result<HeadCheck>;
}
```

- `comments::compare_threads(before, after)`:新しいコメントの数と、ほかの変化の有無を返す(9b の 7 の比べ方)。
- 段 5 で `PENDING` のコメントを外していた所(`parse_page`)は、外さず `pending` を付けて返す形に替える。`pending_review` の判定は段 5 のまま。① の時点では、`ReviewSink::threads`(app の `fetch_review_comments` が呼ぶ口)が `PENDING` を外した形で返す(`parse_page` は印を付けて返し、`threads` の既定で外す。印つきの形は別の口(`threads_with_pending`)で返す。`threads` の形は変えない)。②a で一覧とスレッドの段がその印を扱えるようになってから、app が印つきの形を受け取る。年表の吹き出しも ②a で印を扱う(それまでは `PENDING` を外した形を使う)。
- `Etags`・`Changed`・`HeadCheck` の形は ① で決める。`Changed` は head の結果とコメントのページの結果を別々の `Result` で持ち、コメントのページはページごとに ETag と「中身があったか・空になったか」を返す(知っているページの数を、GraphQL の読みが通ってから app が増やし減らしするため)。`HeadCheck` は 304 か、200 と head の oid と ETag。
- 文言(英語の元。`en.json` に足し、`ja.json` に訳す。実装のキーが正):`Save`・`Edit failed`・`Delete failed`・`Delete comment?`・`Delete {login}'s comment?`・`edited`・`Comment was deleted`・`Delete another user's comment?`・`· Editing`・`Saved straight to GitHub. Not a draft.`・`Discard changes?`・`Keep editing`・`Retry`・`This can't be undone.`・`Hidden · {reason} · {login}`・`Hidden · {login}`・`{count} resolved · shown`・`· {count} pending`・`Show`・`New commits were pushed`・`{old} → {new}`(短い sha。訳さない決まった形でキーにしない)・確かめた時刻(`Checked {time}`)・理由の語(`spam`・`abuse`・`off-topic`・`outdated`・`duplicate`・`resolved`)・`Pending`(1 件ごとの印。段 5 の `comments.pending`(`Pending review on GitHub`)とは別のキーにする)・`{n} new comment(s)`・`Comments updated`(帯の文。`Reload` のボタンは別に並べる)・`Outdated`。`Edit`・`Delete`・`Discard` は段 5 のキー、`Reload` は段 2 のキー(`review.reload`)を使う。日本語の例:`保存`・`編集に失敗`・`削除に失敗`・`削除する?`・`{login} のコメントを削除する?`・`編集済み`・`非表示 · {reason} · {login}`・`非表示 · {login}`・`送っていない`・`新しいコメント {n}`・`コメントが変わった`。訳は ja.json の決まり(短く、カタカナ語は訳さない)で、PR で決める。

### 8b. 下書きの守り(⑤)

段 5 の nit(#3 の #27 の 2 件)のうち、下書きが失われるか二重に送られるものを直す。ユーザーの答え(2026-12-07)に沿う。

**2 つの窓で同じ PR の下書きを書かない**

- 下書きのファイルの隣に専用の lock(`…/pr-<番号>.json.lock`)を置く。読むだけでは作らず、最初に書き始めるとき(書く欄を開く・下書きを消す・`Send` など)に排他で握り(UI のスレッドでは待たずに 1 回試し、握れなければ裏で 100ms まで試し直す。そのあいだの別の書く操作は `busy` の知らせ)、握ったら下書きのファイルを読み直してから書く。握ったあとは、窓がその PR を開いているあいだ握り続ける。PR ごと読み込み直しても、同じ PR なら握ったままにする(下書きの無い PR に lock のファイルを残さないため。書き始めたが保存しなかった lock(下書きのファイルが無いもの)は、掃除のたびに、握れたら消す)。
- 握れなかった窓は、下書きを読むだけにする。下書きは描くが、書く欄(`+`・`a`・`Reply`・下書きの `Edit`・`Delete`)と `Send` を止め、知らせの行に帯 `Drafts open in another window` と `Retry` を出す。`Retry` を押すと握り直し、握れたら書ける窓に戻る(PR の読み込み直しでは、読むだけの状態を保つ)。読むだけの所(下書きを読む・掃除の下見)は lock に触れない。握っている lock のファイルが消えたか差し替わったら、読むだけにして `Retry` を出す。
- lock のファイルを開けない(権限など)ときも読むだけにし、帯は下書きの保存の失敗のもの(`comments.draft_error`)にして、伏せ字を通したエラーを標準エラーに 1 回出す。閉じた PR の掃除では、下書きのファイルと一緒に lock のファイルも消す。
- 段 4 の worktree の lock(`WorktreeLease`)は同じ worktree しか守らない。同じ PR が別の worktree になる場合(手元の clone の設定を替えた、など)も守るため、下書きに別の lock を置く。

**送れたか分からない(`Unknown`)あとの二重送りを防ぐ**

- 送りの段(レビュー 1 つ、または返信 1 件)が `Unknown` で止まったら、その段の下書きに「確かめ待ち」(`unconfirmed`。送り始めた時刻を持つ)を付けて、すぐ下書きのファイルに書く。開き直しても残る。レビューの段では、その段の下書きを同じ組として控える(まとめの有無にかかわらず)。組のどれか 1 つが当たれば、組ごと送れたものとして消す。
- 確かめ待ちの下書きは `Send` から外し(N に数えない)、編集もできない。確かめ待ちがあるあいだは `Approve`・`Request changes` を送らない(段 5 の「送れていないコメントを残したまま承認しない」)。確かめの段に `Checking whether it was sent` と、その下書きの一覧(`Delete` つき)を出す。
- 突き合わせ:`Send` の確かめの段を開くときと、下書きを読むとき(読むときはメモリの中だけで、保存は書き始めのとき)に、いま当てているスレッドの読みで確かめる。読みが欠けなく(`Threads::complete`)、自分の `PENDING` のレビューも無いときだけ突き合わせる。欠けた読みや読めていないあいだは、確かめ待ちのままにする。
  - コメントの下書き:自分が書いた(`author` と `viewer` を大文字・小文字を見ずに比べる)、`PENDING` でないコメントのうち、書いた版(`originalCommit`)が下書きの T と同じで、path・行・側が同じで、本文が同じ(行の終わりと末尾の空白・改行の違いは見ない)ものがあれば、送れたものとみなして下書きを消す。
  - 返信の下書き:自分が書いた、`PENDING` でない返信のうち、同じ根(`replyTo` が下書きの宛先)にあって本文が同じものがあれば、送れたものとみなして下書きを消す。
  - どちらも、そのコメントの作った時刻が、送る前に読んでいたコメントのうちいちばん新しいものの作った時刻(GitHub の時刻)以降のものだけを当てる(その時刻に、送る前からあったコメントは id で除く。前に同じ本文を書いていたものと取り違えないため。手元の時計と GitHub の時計のずれに左右されないため)。
  - 当ては 1 対 1(1 つのコメントは 1 つの下書きにだけ)。同じ送りで先に通った段が作ったコメントは、その段の答えの id(レビューの id、返信のコメントの node id)で除く(答えに id が無かったときは、同じ当て先と本文のコメントをその数だけ先に除く)。
  - 下限は送る前に当てている読みから作る。`Retry` などで lock を握って下書きを読み直したときは、そのあとに始めたコメントの読みが当たるまで `Send` を押せない(古い読みの下限で、ほかの窓が送ったコメントに当たらないため)。`Send` は読みが欠けていても止めない。ただし、欠けた読みから作った下限で `Unknown` になった下書き(とまとめの組)は、2 分の猶予では確かめ待ちを解かず、`Send` から外したままにする。次に欠けなく読めた読みで突き合わせ、当たれば消す。当たらなくても自動では戻さず、ユーザーが消すまで待つ(ユーザーの答え 2026-12-07)。
  - 当てるものが無ければ、確かめ待ちを外して、ふつうの下書きに戻す。ただし、送り始めた時刻から 2 分たっていない読みでは外さない(GitHub がまだ作り終えていないことがあるため)。返信の下書きで、根のスレッドが 100 件で切れているときも外さない(コメントの下書きは新しいスレッドを作るので、同じ path の切れたスレッドでは止めない)。
  - まとめを載せたレビューが `Unknown` で止まったら、まとめ(本文と種類)にも確かめ待ちを付ける。同じレビューのコメントの下書きのどれか 1 つが当たれば、レビューは 1 度に作られるので、まとめと、同じレビューのほかの下書きも(当たらなくても)送れたものとして消す。どれも当たらないまま 2 分たってふつうの下書きに戻ったら、まとめの確かめ待ちも外す。組の下書きをユーザーが消して残らなかったときは外さない(レビューが作られたかが分からないので、ユーザーがまとめを消すか書き直すまで待つ)。確かめの段を開いたあとに外れたら、開いている段の欄と種類にまとめを入れ直す。まとめの確かめ待ちは、欄に字を打っただけでは外さず、`Send` を押したときに外す。コメントの無いレビュー(`Approve`・本文だけの `Comment`)は当てるものが無いので、確かめの段にまとめも `Checking whether it was sent` として出し、ユーザーがまとめを消すか書き直すまで、送る列から外す。
  - 確かめ待ちの保存が失敗しても、`Unknown` として確かめの段を閉じる(保存の失敗も帯で知らせる)。
- 送れたかどうかを、ユーザーに聞かない。

**レビューの種類を下書きに残す**

- 下書きのファイルの `review` に、まとめの本文と並べて種類(`event`:`COMMENT`・`APPROVE`・`REQUEST_CHANGES`)を持たせる。まとめを書くときに一緒に書き、まとめを載せたレビューが通ったら一緒に消す。
- 次に `Send` の確かめの段を開くとき、残っている種類を選んだ形で開く(返信のあとにレビューの送りが落ちても、選んだ `Request changes` が `Comment` に戻らない)。これは段 5 の「種類は残さず、次の `Send` でもいつも `Comment` から選び直す」を替える。残っていなければ、段 5 のとおり `Comment`。

**触るファイル**

core の `drafts.rs`(lock、`unconfirmed`、`review.event`、突き合わせ)と `send.rs`(`Unknown` で確かめ待ちを付ける)、app の `comments/write.rs`(読むだけの窓)と `comments/submission.rs`(確かめ待ちの出し方、種類の引き継ぎ、確かめの段を開くときの突き合わせ)、`en.json`・`ja.json`。`review/comments.rs` は触らない(突き合わせは、確かめの段を開くときと下書きを読むときに行う)。

### 9. 段 6 の PR の分け方

まとまりごとに分ける。②a・②b・③ は同じファイル(`comments/section.rs`・`comments/write.rs`・`en.json`・`ja.json` など)を触るので、並べずに順に切る。順番は docs → ① → ②a → ②b → ③ → ④。

- **docs**:この節と、段 5 の「段 5 で決めないこと」の書き換え、段の表の段 6 の行(この PR)。
- **① core**:`comments.rs`(問い合わせに `id`・`viewerCanUpdate`・`viewerCanDelete`・`lastEditedAt`・`isMinimized`・`minimizedReason`・`isOutdated` を足す。`PENDING` のコメントに印を付けて返す形(既定は段 5 と同じく外す。9b の 8)。`ReviewSink` に `edit`・`delete`・`changed`・`head`・`threads_with_pending` を足す。304 の見分けとページごとの ETag。`threads()` と `resolve()` の時間切れ。`compare_threads`、根の無いスレッドの根の代わり(9b の 4)、`Threads::complete`・`Thread::truncated`・`Thread::rootless`。`complete` はページをまたいで AND で合わせる)、`config.rs`(`[comments] refresh_minutes`)。`Comment`・`Thread` に `#[derive(Default)]` を付け(いまの項目はどれも `Default` を持つ)、app の試験で構造体を直に組む所(`comments/blocks.rs`・`comments/section/tests.rs`)は `..Default::default()` を足すだけにする(① で触る app のファイルはこれだけ)。偽の gh で試す。`en.json`・`ja.json` には core の知らせ(`refresh_minutes` の範囲の外、ETag・304 の読みの失敗など)のキーだけを足し、画面の文言は ②a 以降で足す。画面と関わらないので、docs のマージのあとに始めてよい。
- **②a app:見せ方をそろえる**(① と #32(年表の描き直し)のマージのあとの main から切る):9b の 1(解決済みを一覧で開ける、`Outdated`、`Hidden`、`Pending`。core の `place` の数(`Placement` の解決済み・未解決)と、app の進みの数・解決の数(`comment_progress_label`・`update_placement_resolution_counts`)から、根が `PENDING` のスレッドを外す)と、返信の宛先の直し(9b の 4。`PENDING` でなく、`fullDatabaseId` があり、`replyTo` の無い最初のコメント。根の無いスレッドと、そういうコメントが無いスレッドは宛先無しで `Reply` を出さない)。app の `comments/section.rs` と一覧、`comments/write.rs` の `thread_root`、`comments/submission.rs` の送れる返信の宛先、`Rootless::Unknown` のときに前の判定と根の id を引き継ぐ app の控え、返信が断られたあとに `Reply` を出さない控え、`review/comments.rs`(印つきの形を受け取る。置き場所(`place_with_anchors`・`retain_commits`)も、描く所が引くのと同じ印つきの並びで作る(並びの位置で引き合うため)。年表のコメント列(#32 で描き直した `review/timeline_view.rs` と `review/comments.rs` の `timeline_comment_items`)にも、9b の 1 の `Hidden`・`Outdated`・`Pending` を当てる。吹き出しの中での畳み方と札の置き方、年表の行のコメントの数で根が `PENDING` のスレッドをどう数えるかは ②a で決める。②a の決め:吹き出しの最初の行は根(根の代わり)から取り、根が隠されていれば本文の代わりに `Hidden · {reason} · {login}` を出す(本文は出さない。開くのはスレッドの段で)。`Outdated` と `Pending` は、吹き出しの書いた人の横に小さい札で出し、根が `PENDING` の吹き出しは薄く描く。年表の行のコメントの数には、ほかの数と同じく根が `PENDING` のスレッドを数えない(吹き出しは出す))、`en.json`・`ja.json`。`--capture` で before/after を撮る。
- **②b app:編集・削除**:9b の 2〜4。app の `comments/section.rs`(`Edit`・`Delete` のボタンと `Tab` の順、削除の 2 段、`edited`)、`comments/write.rs`(書く欄の行き先に、送ったコメントの編集を足す)、新しいファイル `comments/edit.rs`(PATCH・DELETE を背景で送り、失敗の帯を出し、読み直す)、`en.json`・`ja.json`。②a と同じファイルを触るので、②a のマージのあとの main から切る。
- **③ app:自動の読み直し**:9b の 5〜7。app の `review/comments.rs`(読んだ結果を持っておく形と、帯から当てる流れ)、`review.rs`(窓の前後の切り替えの observe と時刻の task、帯の置き場、`r`)、`comments/resolve.rs`(読み直しとの重なり)、`comments/submission.rs`(段 5 の知らせの行との分け)、`comments/edit.rs`・`comments/write.rs`・`comments/section.rs`(`Edit` で開く前に持っている結果を当てる、送っているあいだ `Edit` を押せない、消えたコメントの欄を固定の面に移す)、`keys.rs`、`en.json`・`ja.json`。②b のマージのあとの main から切る。
- **⑤ 下書きの守り**(②a-1 のあと、②b の前):9b の 8b。core の `drafts.rs`・`send.rs`、app の `comments/write.rs`・`comments/submission.rs`、`en.json`・`ja.json`。
- **④ 確かめ**:段 5 の ④ と同じく、自分のリポジトリに確かめ用の draft の PR を立てて流す(外向きの操作なので、流す前に束ね役の OK を取る)。確かめること:自分のコメントと返信の日本語の本文での編集(GitHub の画面に出ること)、返信と、返信の無い根と、返信のある根の削除(根の消えたスレッドの見え方と、`Reply` が通るか)、ETag(変わっていなければ 304、コメントを足すと 200、GitHub の画面での `Resolve` と隠すで comments の ETag が変わらないこと)、自動の読み直し(GitHub の画面で足したコメントが 3 分以内か窓に戻ったときに帯で出て、`Reload` で書きかけとスクロールが保たれること)、隠したコメントと自分の `PENDING` のコメントの出方、`minimizedReason` の実際の値、REST のコメントの一覧に自分の `PENDING` が入るかと、GitHub の画面でレビューを送ったときに comments の ETag が変わるか(変わらなければ、`pulls/<番号>/reviews` も ETag の確かめに足す)。直しが要れば PR にする。
- **終わりの条件**:自分のリポジトリの PR で、送った日本語のコメントの編集と削除がアプリから行え、GitHub の画面で足したコメントが帯で知らされ、`Reload` で書きかけを失わずに出ること。
### 10. 実装で詰めること

設計のレビューで出た細かい場合分けのうち、ここでは決めず、実装の PR でコードと試験に照らして決めるもの。

- 自分の操作のあとの読み直しが失敗したとき、自分が送ったコメントを新しいコメントに数えない決め方(`createdAt` と手元の時計の比べはずれうる。POST の答えからコメントの id を取る案)(③)。
- `reviewThreads` のページの cursor(① で決めた):位置で数えるものではない。読むだけの gh で取った cursor(`Y3Vyc29yOnYyOpK0…`)を base64 で開くと `cursor:v2:` のあとに MessagePack の `[作った時刻, スレッドの数の id]` が入っており、作った時刻と id で次の位置を決める形(keyset)だった。ページを読むあいだに前のページのスレッドが消えても、次のページの先頭は飛ばない(読むあいだに足されたスレッドは、時刻が新しいので後ろのページに入る)。そこで `totalCount` での欠けの判定は足さない。

## 10. nix(flake の案)

flake.nix はまだ入れない。試しで通った形をもとにした案:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };
  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachSystem [ "aarch64-darwin" "x86_64-linux" "aarch64-linux" ] (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        lib = pkgs.lib;
        linuxLibs = with pkgs; [ wayland libxkbcommon libxcb libx11 vulkan-loader fontconfig freetype ];
        runtime = with pkgs; [ git gh ];
        fallback = with pkgs; [ ruby-lsp typescript-language-server typescript_5 ];
        hunk-review = pkgs.rustPlatform.buildRustPackage {
          pname = "hunk-review";
          version = "0.1.0";
          src = lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config pkgs.makeWrapper ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.rustPlatform.bindgenHook ];
          buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux linuxLibs;
          # macOS:Cargo.toml で gpui-pre-platform に runtime_shaders を付けるので、Xcode の metal は要らない
          postFixup = ''
            wrapProgram $out/bin/hunk-review \
              --prefix PATH : ${lib.makeBinPath runtime} \
              --suffix PATH : ${lib.makeBinPath fallback} \
              ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux
                "--suffix LD_LIBRARY_PATH : ${lib.makeLibraryPath linuxLibs}"}
          '';
          meta.mainProgram = "hunk-review";
        };
      in {
        packages.default = hunk-review;
        apps.default = { type = "app"; program = lib.getExe hunk-review; };
        devShells.default = pkgs.mkShell {
          inputsFrom = [ hunk-review ];
          packages = with pkgs; [ cargo rustc rust-analyzer clippy rustfmt ];
        };
        formatter = pkgs.nixfmt;
      });
}
```

```toml
# Cargo.toml(抜き出し)
[dependencies]
gpui = { package = "gpui-pre", version = "=0.3.14" }
gpui_platform = { package = "gpui-pre-platform", version = "=0.3.14", default-features = false, features = ["font-kit", "wayland", "x11", "runtime_shaders"] }
```

- `git`・`gh` は要るものなので `--prefix`、言語サーバーは予備なので `--suffix`(決めたこと #6)。
- lievre-gpui を git の依存で使うなら、`cargoLock.outputHashes` にその分のハッシュを書く。
- macOS では `.app` にまとめずに CLI として起こす(試しはそれで窓が開いた)。`.app` にするのは後の段。
- ビルドに 6〜7 分かかるので、CI では Nix のキャッシュ(magic-nix-cache など)を使う。
- README に `nix run github:shiroinock/hunk-review -- owner/repo#123` を書く。

## 11. 作る順番

| 段 | 中身 | 終わりの条件 |
|---|---|---|
| 0a | lievre の GPUI 版の土台(lievre の側):gpui-pre の上に、Paper と Ink のトークンをテーマに写す、OS の外観に従う切り替え、Provider・Button・Badge・Checkbox・Kbd | lievre の側で、見本の窓が Paper と Ink の両方で `render_to_image` で書き出せる。開いたまま外観を替えると切り替わる |
| 0b | lievre の CodeView(L0)と色分け(L3)、トークン T4:9000 行のファイルを全文で、tree-sitter の色付きで描く。段 1 で使う FileTab(L4)・FileListItem(L5)と、DiffLine(L1)の最初の形(行の地の色と `+`/`−`)も作る | 試しと同じ 9000 行が、gpui-kit なしで同じくらい軽く描ける |
| 1(hunk-review の最初の PR) | flake・Cargo の骨組み、`hunk-review <PR>` で PR を開き、キャッシュの clone と worktree を作り、PR のファイルを一覧とタブで開き、ファイルの全文を CodeView で出す。足した行・消した行の地の色までは付ける(DiffLine の最初の形)。gh の包みの設定。linux の `nix build` を CI で確かめる | 公開のリポジトリの PR を開いて、全ファイルを省略なしで見られる。`nix flake check`・`nix build` が通る |
| 2 | lievre の L1(語の単位の強調まで)・L2・L10 とトークン T1・T3 で画面を組む。hunk の溝(sticky のチェックボックスと `+`)と、見た印。印の保存と、push のあとの引き継ぎ | 印を付けて閉じ、開き直しても残る。push のあとに読み込み直すと、中身が変わっていない hunk の印だけが残る |
| 2b | 左右の見せ方:lievre の L8・L9 とトークン T2、1列との切り替えと、その覚え方 | 左右でも全文が最後まで並び、空の行で高さがそろう。切り替えても見た印が変わらない |
| 3 | LSP:TypeScript と Ruby の定義へのジャンプ、PR の外のタブ(L7)、戻る。信頼の設定 | TS のリポジトリと、信頼した Ruby のリポジトリで、PR のファイルからリポジトリの中の定義へ飛べて、戻れる。信頼していないリポジトリと、信頼したリポジトリへのフォークの PR・依存の定義を変える PR(push で変えたときも)で、`bundle install` が流れず、worktree の Ruby のファイルが読み込まれない |
| 4 | hover、下の帯(L6)、キー操作、手元の clone を使う設定、古い worktree の掃除 | 1 日の自分のレビューに使える |
| 4b | 付けたときの版との差分と年表:文言の機構(英語が元・日本語は JSON)、印を任意の T に付けられること、PR の年表と `Hunks at <T>`、`Compare from`(`Last viewed`・`Pinned`・`main`)の左右比較、`Space` と `Not marked`、`変更` の判定(行の写し)、印の非公開の ref とその掃除、取れないときの出し方(「段 4b の画面と印のかたち」) | 印を付けた hunk が push で変わったとき、`Last viewed` から見た版との差分だけが見える。どの版にも印を付けられ、`push -f` で消えた版は印があれば年表に点線で出て比べられ、取れなければ `前回の版なし`。`Space` で PR の差分に無い変化には `Not marked` が出る。画面の文言は `en.json` が元で `ja.json` で日本語になる |
| 5 | コメント:スレッドを読んで年表・一覧・差分に置く、`buried` と書いた版 → T の断面、`Resolve`、Textarea(IME)で行の範囲に書いて下書きに置き、`Comment`・`Approve`・`Request changes` でまとめて送る(9) | 自分のリポジトリの PR に、日本語のコメントが付き、`Resolve` まで流れる(9 の ④) |
| 6 | コメントの編集・削除と読み直し:送ったコメントの編集・削除(`viewerCanUpdate`・`viewerCanDelete`)、見せ方を GitHub にそろえる(解決済み・`Outdated`・隠したコメント・`PENDING`)、ETag での時刻の確かめと窓に戻ったときの読み直し、帯と `r`(9b) | 自分のリポジトリの PR で、日本語のコメントの編集と削除がアプリから行え、GitHub の画面で足したコメントが帯で知らされ、`Reload` で書きかけを失わずに出る(9b の ④) |

段 0 のいまの進み(lievre の正式化の段 ① crate と flake、② tokens から Rust、③ Linux の CI、④ 配置の検査、⑤ 字間と `chws`、⑥ hunk-review の段 0 の部品 との対応):

- 0a:おおむね ①②(lievre#77・#78)と試作(#75)で済んだ。残りの Checkbox・溝の GutterCheckbox・Kbd などは ⑥ で作る。
- 0b(CodeView・tree-sitter の色分け・T4、9000 行と、L4・L5・L1 の最初の形):④ のあと ⑥ で作る。
- ③④⑤ は進行中。段 1 は ⑥ のマージのあとに始める。

最初の PR(段 1)の範囲の案:

- 入れる:`flake.nix`・`flake.lock`・`Cargo.toml`・`Cargo.lock`、`core`(pr・repo・hunk の切り出しとファイル全体の行の並び)と `app`(一覧・タブ・全文の表示。段 0 の lievre の部品を使う)、設定の読み込みと gh の包み、`core` の試験(差分と hunk の切り出し、全文の行の並びに hunk の外の行が全部入ること)、README の使い方、CI での `nix build`(darwin と linux)。
- 入れない:見た印、LSP、コメント、hunk の溝、左右の見せ方(段 2 以降)。段 1 の見せ方は1列だけ。
- 段 0 が lievre の側で済んでいることが前提になる。lievre-gpui がまだ出ていなければ、段 1 は lievre-gpui の git の commit を指して進める。
