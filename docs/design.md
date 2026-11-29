# hunk-review の設計(案)

[README](../README.md) の要件を、どう作るかの案。まだ実装はなく、この文書の OK が出てから作り始める。

- 作り方は GPUI(Zed の UI フレームワーク)を軸にする。見極めの結果は「1. GPUI で作れるか」にある。
- 足りない画面の部品は、hunk-review の中で作らず、デザイン言語と部品集の [lievre](https://github.com/shiroinock/lievre) の GPUI 版の部品として作る(「5. 部品の出どころ」)。
- 定義へのジャンプを最初に効かせる言語は、Ruby と TypeScript。

## 0. 決めてほしいこと

設計の中で、ユーザーの判断が要るものをここにまとめる。各項目の詳しい理由は本文にある。

| # | 決めること | 案(推し) | ほかの道 |
|---|---|---|---|
| 1 | GPUI で進めるか | 進める。版を `=` で固定し、上げるときは手で上げる | Tauri 2 + CodeMirror 6(「2. 比べた案」) |
| 2 | lievre の GPUI 版の土台 | gpui-component(gpui-kit)の上に、lievre のトークンと部品を載せる | gpui だけで、部品を全部 lievre で描く |
| 3 | PR のファイルの差分の表示 | lievre に差分の部品(行・hunk の囲み)を作る。中の色分けと仮想化は gpui-component のものを使う | gpui-component の `Diff` をそのまま包む(hunk の頭の帯が作りにくい) |
| 4 | hunk の単位 | git の既定(前後 3 行の文脈でまとまる単位。GitHub の画面と同じ) | 文脈 0 行の、変わった行のかたまりごと(細かく、印が増える) |
| 5 | push のあとの印の引き継ぎ | 消した行と足した行の中身が同じ hunk だけ引き継ぐ。中身が変わった hunk は「見ていない」に戻す | 位置が近ければ引き継ぐ(見落としの危うさがある) |
| 6 | 言語サーバーの入れ方 | 既定は PATH から探す。nix のパッケージは、見つからないときの予備として後ろに足す(`--suffix PATH`) | nix で全部入れて固定する / PATH だけ |
| 7 | PR の head のコードを言語サーバーに読ませる危うさ | 既定では依存を入れない(`bundle install`・`npm ci` を流さない)。リポジトリごとに「信頼する」を付けたときだけ、ruby-lsp の bundle の組み立てを許す | いつも許す / いつも止める |

## 1. GPUI で作れるか

### 見立て

**行ける。ただし版の追従に手間がかかる。** 試しで、9000 行の TypeScript のファイルを省略せずに全体で描き、差分の行の色・語の単位の強調・色分け(tree-sitter)・行の横の印まで出せた。nix でのビルドも aarch64-darwin で通った(Xcode の Metal のコンパイラを使わずに)。危ういのは、GPUI と部品集がどちらも 0.x で、週に1度の版で API が変わること。

### 使える crate と版(2026-11-29 時点)

| crate | 版 | 中身 | メモ |
|---|---|---|---|
| `gpui`(crates.io) | 0.2.2(2025-10) | Zed の公式の公開 | 1年更新が無い。使わない |
| `gpui-pre` ほか `gpui-pre-*` | 0.3.14(毎週) | Zed の main のある時点の写し(`zed@f126950` など) | gpui-component の作者が毎週公開している。Zed の公式の公開ではない |
| `gpui-kit` | 0.11.0(毎週) | gpui-pre と gpui-component・gpui-base・アイコンをまとめたもの | 既定で `runtime_shaders` を入れる |
| `gpui-component` / `gpui-base` | 0.11.0(毎週) | 60 以上の部品(エディタ・差分・タブ・サイドバー・仮想リストなど) | Apache-2.0。GitHub で 2 万以上の星 |
| `gpui-fast` | 0.1.19 | gpui-pre を速くした別の写し | 入れない |

gpui-kit は、`gpui-pre` を `=0.3.14` のように版をぴったり固定して公開している(緩い指定で週ごとの版が混ざって壊れた、と Cargo.toml に書いてある)。hunk-review も同じく `gpui-kit = "=0.11.0"` で固定し、`Cargo.lock` をコミットする。

### どこまで既製で、どこから自前か

| 要るもの | gpui-kit 0.11.0 にあるもの | 自前で作るもの |
|---|---|---|
| コードエディタ | `Editor`(読むだけにもできる)。行番号・折りたたみ・検索・仮想化 | なし |
| シンタックスハイライト | tree-sitter(言語ごとの feature。`tree-sitter-ruby`・`tree-sitter-typescript` がある)。syntect も選べる | なし |
| 大きいファイルを省略せずに描く | `Diff` も `Editor` も仮想化して描く。9000 行で、窓を開くまで 0.1〜1 秒、メモリはおよそ 70 MB | なし |
| 差分の行の強調 | `Diff`:全文の patch を渡すと、ファイル全体を1列で出し、消した行・足した行・語の単位の強調を描く。`Editor`:範囲の塗り(`RangeDecoration`)と溝の印(`GutterDecoration`) | 差分を「全文の patch」にして渡すところ |
| 行の横の印(hunk の「見た」) | `Diff` の `gutter_markers` と `render_gutter_marker`(任意の部品を溝に置ける)。`annotations`(行の下に任意の部品を差し込める) | hunk の頭の帯(画面の案の形)。lievre の部品にする |
| タブ | `tab` の部品、`dock` | PR 内/外のグループ分け、タブの一覧 |
| LSP のつなぎ込み | `Editor` に `DefinitionProvider`・`HoverProvider` などの口がある(LSP の型は `lsp-types`)。`Diff` は `on_text_click` で、押した文字の位置(行と桁)をくれる | LSP のクライアント(言語サーバーを起こし、JSON-RPC で話す部分)。gpui-kit には無い |

`Editor` は、消した行を本文の中に出せない(0.11.0 の時点)。main の枝には、行の帯(`LineDecoration`)や空の行(`Spacer`)が足されているが、まだ公開版に無い。なので、PR のファイルは差分の部品で出し、PR の外のファイル(定義へのジャンプで開くもの)は `Editor` で出す、と分ける(「4. 画面」)。

### 試しで確かめたこと

試しのコードは PR に入れていない(手元の作業場所に置いた、170 行ほどの Rust と試しの flake)。

- `gpui-kit = "=0.11.0"`(tree-sitter-typescript・tree-sitter-ruby の feature つき)で、窓を開く hello world が動いた。依存は 818 個、すべて crates.io から取れて、git の依存は無い。
- 9000 行の `.ts` を、2 つのやり方で描いた。
  - `Diff`:`git diff --no-index -U1000000` の全文の patch を渡し、`with_context_lines(None)`。ファイル全体が1列に出て、消した行が赤、足した行が緑、変わった語が濃く、行の横の溝に hunk の頭の印(ボタン)が出た。
  - `Editor`(読むだけ):head のファイルを出し、足した行に塗りと溝の線が出た。消した行は出せない。
  - どちらも tree-sitter の色分けが効いた。
- 画面の証跡は、画面収録の権限を使わず、GPUI の `Window::render_to_image`(test-support の feature)でアプリ自身が窓の中身を PNG に書き出して取った。窓が裏にあると再描画されないので、書き出しの前に `window.draw` で描き直させる必要があった。
- バイナリは 30 MB ほど(リリースビルド)。

### nix でのビルド

確かめたこと:

- aarch64-darwin:`rustPlatform.buildRustPackage`(`cargoLock.lockFile` だけ。`outputHashes` は要らない)で `nix build` が通り、`nix flake check` も通った。ビルドは 6〜7 分。
- Metal のシェーダー:gpui は既定ではビルドの中で Xcode の `metal` コマンドでシェーダーを焼く。gpui-kit は `gpui-pre-platform` に `runtime_shaders` を付けているので、シェーダーは起動したときに Metal のフレームワークが焼く。ビルドのログに `xcrun`・`metal` の呼び出しは無かった。nixpkgs の `zed-editor` も同じ理由で `gpui_platform/runtime_shaders` を付けている。
- 出来たバイナリは `/System/Library/Frameworks` の Metal・AppKit などにだけつながり、`/usr/local` や `/opt/homebrew` を指さない。
- x86_64-linux・aarch64-linux:`packages.default` と `devShells.default` の評価が通った(drv が作れた)。

確かめられなかったこと:

- linux のビルドと起動。手元に linux のビルダーが無い。gpui の linux の描画は wgpu(Vulkan)で、`wayland`・`libxkbcommon`・`libxcb`・`libX11`・`vulkan-loader`・`fontconfig`・`freetype` を要る。実行時に `LD_LIBRARY_PATH` で渡す(nixpkgs の zed と同じやり方)。CI(GitHub Actions の ubuntu)で `nix build` を流して確かめる、を最初の PR に入れる。
- 手元の nix は sandbox が切ってある。`--option sandbox true` を付けたビルドも最後まで通った(Xcode に手が届かない状態でも焼ける)。ただし `--rebuild` で比べると、出来たバイナリが1回目と同じにならなかった(ビルドの再現性。Rust の darwin のビルドではよくある)。困るのはキャッシュの比較くらいなので、後で見る。

### API の安定性と、版を固定して付き合う方法

- gpui-pre・gpui-kit とも、毎週版が出て、0.x のうちは壊れる変更が入る。試しでも、手元に取った main の枝にある `LineDecoration` が 0.11.0 には無く、書き直しになった。
- 付き合い方:
  - `gpui-kit = "=0.11.0"` のように `=` で固定し、`Cargo.lock` をコミットする。gpui-pre は gpui-kit が `=` で固定しているので、それに従う。
  - 上げるのは月に1度ほど、まとめて手で上げる。上げる PR では、gpui-kit の release-notes を読み、試験と見た目の書き出し(`render_to_image`)で確かめる。renovate などの自動の上げは、gpui-kit の系統だけ止める。
  - gpui を直接さわるところを lievre の GPUI 版と hunk-review の画面の層に閉じ込め、データの層(git・gh・hunk・印・LSP)は gpui に依らない crate に分ける。版の変更が画面の層だけで済むようにする。

## 2. 比べた案:Tauri 2 + CodeMirror 6

| 観点 | GPUI(gpui-kit) | Tauri 2 + CodeMirror 6 |
|---|---|---|
| コードエディタ | `Editor` がある | CodeMirror 6 がある。成熟している |
| 差分 | `Diff` がある。全文の1列の表示が出来た | `@codemirror/merge`(6.13)の `unifiedMergeView` で、全文に消した行を差し込んで出せる。hunk ごとの操作の口もある |
| 色分け | tree-sitter | Lezer(TypeScript)。Ruby は `@codemirror/legacy-modes` で、Lezer の文法は無い |
| 大きいファイル | 仮想化。9000 行で軽い | CodeMirror は見えている所だけ描くので、数万行でも軽い |
| 行の横の印・行の下の部品 | 溝の印と、行の下の差し込み | gutter と block widget で自由に作れる |
| タブ・一覧 | 部品がある | Web の部品で作る(lievre の React 版がそのまま使える) |
| LSP | エディタに口がある。クライアントは自前 | `codemirror-languageserver` などがある。サーバーは Rust 側で起こし、IPC でつなぐ |
| 軽さ | 1つのバイナリ(30 MB ほど)。メモリは少ない | バイナリは小さいが、WebView のプロセスが要る。メモリは GPUI より多い |
| nix | Rust だけ。`buildRustPackage` 1つで済んだ | Rust と npm の2つのロックファイルと2つのビルド(`buildNpmPackage`・`cargo-tauri.hook`)。linux では WebKitGTK(`webkitgtk_4_1`)を要る |
| API の安定性 | 0.x、毎週変わる | Tauri 2 も CodeMirror 6 も安定版で、壊れる変更は少ない |
| lievre | GPUI 版をこれから作る | React 版をそのまま使える |

GPUI を選ぶときの危うさ:

- **版の追従**:毎週の版で API が変わる。固定して手で上げる(上の「付き合い方」)。
- **出どころの細さ**:gpui-pre は Zed の公式の公開ではなく、gpui-component の作者が写して公開している。止まったら、Zed の git を直接指す(`git` の依存。nix では `outputHashes` が要る)か、写しを自分で公開することになる。
- **文書の少なさ**:API の説明は、ソースの doc コメントと example が頼り。
- **linux の確かめが後になる**:手元でビルドも起動もできていない。Wayland・X11・Vulkan のまわりの不具合は、CI と実機で見るまで分からない。
- **日本語入力**:コメントを書く段で IME が要る。gpui は macOS の IME に対応しているが、試しでは確かめていない。
- **lievre の GPUI 版がまだ無い**:部品を作る手間が hunk-review の前に来る。Tauri なら React 版がある。

それでも GPUI を推すのは、要件の「軽量」と「大きいファイルを省略しない」に一番まっすぐで、nix のビルドも Rust だけで済み、ユーザーが GPUI で作ることに関心を持っているから。

## 3. 全体の形

```text
hunk-review(バイナリ)
├─ app        画面の層。gpui-kit と lievre-gpui を使う
├─ core       gpui に依らない層
│  ├─ pr      gh を呼んで PR の情報を取る
│  ├─ repo    git でキャッシュの clone・worktree・差分を扱う
│  ├─ hunk    hunk を切り出し、識別子を付ける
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
│ hunk-review  │ #58 PR のタイトル          [下書きのコメント 1 件] [まとめて送る] │
│              │ owner/repo · head → base · head 3f9c2e1               │
│ PR のファイル(4)├──────────────────────────────────────────────────────┤
│  a.rb    1/3 │ a.rb 1/3 │ b.rb 0/2 │ c.rb 済 ┊ lib/x.rb [PR の外]       │ ← タブ
│  b.rb    0/2 ├──────────────────────────────────────────────────────┤
│  c.rb  済 2/2 │  12  12     def foo                                   │
│              │ ┌[✓ 見た] @@ -20,4 +20,6 @@  2 行を足した  [コメントを書く]┐│ ← hunk の頭の帯
│ 定義から開いた │ │ 20     −   old                                     ││
│ (PR の外・1)  │ │     20 +   new                                     ││
│  lib/x.rb    │ └──────────────────────────────────────────────────┘│
│              │  30  32     end                                       │
│ 見た hunk 3/11 ├──────────────────────────────────────────────────────┤
│ ▓▓▓░░░░░░░   │ ● ruby-lsp つながっている · head 3f9c2e1 · ⌃- 戻る       │ ← 下の帯
└──────────────┴──────────────────────────────────────────────────────┘
```

- **左の帯**:開いているタブの一覧を、「PR のファイル」と「定義から開いた(PR の外)」の2つのグループに分けて出す。PR のファイルは、開いていなくても全部並べ、hunk の進み(`見た数/全体`、全部見たら「済」)を出す。一番下に、PR 全体の進み。
- **タブ**:ファイルごとに1つ。PR のファイルのタブと PR の外のタブの間に区切りを置き、PR の外のタブには「PR の外」の印を付ける。
- **PR のファイルのタブ**:ファイル全体を1列で出し、変わった所を差分で見せる(消した行も本文の中に出す)。hunk ごとに、頭に帯(「見た」のチェック、範囲、要約、コメントを書く)を置き、hunk を囲む。
- **PR の外のタブ**:head のチェックアウトからファイルを読み、読むだけの `Editor` で出す。上に「このファイルは PR に含まれていない。〜の定義へのジャンプで開いた」の帯と、ジャンプ元へ戻る口を置く。見た印は付けない。
- **定義へのジャンプ**:⌘(linux は Ctrl)を押しながらクリック、または F12。行き先が PR のファイルならそのタブを開いて行へ送り、PR の外なら PR の外のタブを開く。⌃- でジャンプ元へ戻る(戻る先は履歴で持つ)。
- **下の帯**:言語サーバーのつながり、いま読んでいる head、キーの手引き。
- **キー**:j/k で次・前の hunk、Space で見たの切り替え(どちらも案。lievre の約束に合わせる)。

## 5. 部品の出どころ

ユーザーの方針で、hunk-review に要る部品が lievre に足りなければ、hunk-review の中で作らず、lievre の部品として作る。lievre はいま React 版と TUI 版があり、GPUI 版はまだ無い(これから試作する)。

### lievre から使うもの(GPUI 版にも要るもの)

画面の案で、React 版の部品をそのまま使っているもの。GPUI 版にも同じ部品を作る。

| 部品 | 画面での使い道 |
|---|---|
| トークン(`@lievre/tokens` の `tokens.json`) | 色・字・余白・角の丸み。GPUI のテーマに写す |
| Provider(テーマ `paper`/`ink`、`typography`・`density`) | 窓の根 |
| Button | まとめて送る、コメントを書く、取り消す、下書きに加える |
| Badge | 下書きのコメントの件数、PR の外、言語サーバーの状態 |
| Checkbox | hunk の「見た」 |
| Textarea | コメントを書く(後の段) |
| Kbd | キーの手引き |

### lievre に足すもの(一覧)

画面の案から見えている、lievre に無いもの。lievre の GPUI 版の部品として作り、できれば React 版・TUI 版にも同じ形を足す。

| # | 部品 | 中身 | 下に使う gpui-kit の部品 |
|---|---|---|---|
| L1 | 差分の行(DiffLine) | 行番号の溝(古い・新しいの2列)、足した行・消した行・文脈の行の地の色と `+`/`−` の印、語の単位の強調 | `Diff` の描き方、または gpui の `list` |
| L2 | hunk の囲み(DiffHunk) | hunk を囲む枠と、頭の帯(見たのチェック・範囲・要約・操作の口)。見た hunk の見た目(薄くする、たたむ) | L1、Checkbox、Button |
| L3 | コードの色分けのトークン | tree-sitter の capture(`keyword`・`string`・`function` など)ごとの色。`paper`・`ink` の両方で AA を満たす | gpui-kit の highlighter のテーマ |
| L4 | 開いたファイルのタブ(FileTab) | ファイル名、進み(`1/3`・済)、PR の外の印、グループの区切り | `tab` |
| L5 | 左の帯のファイルの行(FileListItem) | ファイル名、ディレクトリ、進み、選んでいる状態。グループの見出しと、全体の進みの棒 | `sidebar`・`list` |
| L6 | 下の帯(StatusBar) | 状態の印(つながっている・止まった)、文、キーの手引きを横に並べる | `status_bar` |
| L7 | 知らせの帯(Banner) | PR の外のファイルの説明と、戻る口 | Alert があればそれ |

決めてほしいこと #2・#3 は、ここにかかわる。推しは次のとおり。

- lievre の GPUI 版は、gpui だけで描かず、gpui-kit(gpui-component)の上に作る。エディタ・仮想リスト・入力・IME のまわりを自前で書くのは重いため。lievre のトークンを gpui-component のテーマに写し、見た目は lievre のものにする。
- L1・L2(差分)は、gpui-component の `Diff` に hunk の頭の帯を差し込む口が無いので、lievre で作る。行の色分けは gpui-kit の highlighter、仮想化は gpui の `list` を使い、行と囲みの描き方だけを lievre が持つ。`Diff` の `annotations`(行の下への差し込み)で帯を代わりに出す手もあるが、囲みが描けないので推さない。

### hunk-review だけのもの

- PR を開く・読み込み直すの流れ、タブの開け閉めと履歴(ジャンプ元へ戻る)
- hunk の識別と見た印の引き継ぎ
- LSP のクライアントと、ジャンプの行き先をタブに振り分けるところ
- gh と git の呼び出し、設定

### lievre とのつなぎ方

lievre の GPUI 版が別のリポジトリ(または lievre の中の Rust の crate)になると、hunk-review からは git の依存か crates.io の版で使う。git の依存なら、nix では `cargoLock.outputHashes` が要る。crates.io に出すなら、`=` で固定する。どちらにするかは lievre の側で決める。

## 6. データ

### PR の head のチェックアウト

- キャッシュの clone を、リポジトリごとに1つ持つ:`$XDG_CACHE_HOME/hunk-review/repos/<host>/<owner>/<repo>.git`(bare、`--filter=blob:none`)。
- PR ごとに worktree を切る:`$XDG_CACHE_HOME/hunk-review/worktrees/<host>/<owner>/<repo>/pr-<番号>`。head の commit を detached で取り出す。
- 取り方:`git fetch origin <base の名前> refs/pull/<番号>/head`。フォークからの PR でも `refs/pull/<番号>/head` で取れる。
- push があったら:読み込み直すで fetch し、worktree を新しい head に `git checkout --detach` する。言語サーバーには、変わったファイルを `didChangeWatchedFiles` で知らせる(足りなければ起こし直す)。
- ユーザーの手元の clone には触らない。手元の clone を使いたいとき(大きいリポジトリで取り直しを省きたいとき)は、設定でその clone を指し、そこから worktree を切る(後の段)。
- 古い worktree は、PR が閉じたら(または 30 日使わなければ)消す。`git worktree prune` も流す。

### 差分の取り方

- 差分の元は GitHub の画面と同じく、base と head の分かれ目(`git merge-base <base> <head>`)から head まで。
- git の設定に左右されないよう、`-c diff.algorithm=myers --no-ext-diff --no-color --no-textconv -M` を付ける。
- ファイルの一覧:`git diff --name-status -z -M <merge-base> <head>`。
- hunk の切り出し:`git diff -U3 <merge-base> <head> -- <path>`。これが hunk の単位になる(決めてほしいこと #4)。
- 表示:hunk の範囲と、両方の版のファイルの全文(`git cat-file blob`)から、ファイル全体の行の並び(文脈・消した・足した)を組む。全文の patch(`-U<行数>`)を git に作らせてもよい(試しはこちら)。
- 省略しない:中身はすべて手元の git から読み、GitHub の API の差分(大きいと切られる)は使わない。2 進のファイルは「2 進のファイル」とだけ出す。1 行がとても長いファイル(minify したものなど)は、色分けだけを止める。

### hunk の識別と、印の引き継ぎ

hunk の識別子は、行番号を入れず、中身だけから作る。

```text
key = sha256( 新しい path + "\0" + 消した行を並べたもの + "\0" + 足した行を並べたもの )
```

- 文脈の行(前後 3 行)は入れない。近くの行が変わっても、その hunk の印は消えない。
- 同じファイルに中身が同じ hunk が2つ以上あるときは、上から何番目か(`occurrence`)で分ける。
- push のあと:新しい hunk の key が印の中にあれば、見たとして引き継ぐ。無ければ見ていないにする(中身が変わった hunk は見直す)。決めてほしいこと #5。
- 引き継げなかった印は消さずに残す。前に見た hunk と行が重なる新しい hunk には「前に見たあとで変わった」の印を出す(後の段)。
- ファイルの名前が変わったとき(`-M`)は、新しい path で key を作るので、印は引き継がれない。名前の変更を追うのは後の段。

### 見た印の保存先

- `$XDG_STATE_HOME/hunk-review/marks/<host>/<owner>/<repo>/pr-<番号>.json`(既定は `~/.local/state`。macOS でも `~/Library` ではなく XDG に置く)。
- 中身の案:

```json
{
  "version": 1,
  "pr": { "host": "github.com", "owner": "o", "repo": "r", "number": 58 },
  "marks": [
    { "path": "app/models/a.rb", "key": "sha256:…", "occurrence": 0,
      "viewedAt": "2026-11-29T10:00:00Z", "head": "3f9c2e1…" }
  ]
}
```

- 書くときは、同じディレクトリの一時ファイルに書いてから名前を替える(途中で落ちても壊れない)。
- 設定は `$XDG_CONFIG_HOME/hunk-review/config.toml`、キャッシュ(clone・worktree)は `$XDG_CACHE_HOME/hunk-review/`。パッケージのディレクトリ(Nix store)には書かない。

## 7. gh の呼び出し

- GitHub への読み書きは、すべて `gh` に任せる。アプリは GitHub の API を直接呼ばない。
- 使うもの:
  - PR の情報:`gh pr view <番号> -R <owner/repo> --json number,title,url,state,baseRefName,baseRefOid,headRefName,headRefOid,isCrossRepository`
  - コメント(後の段):`gh api` で review comment の API を呼ぶ(「9. コメント」)。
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
  - ログは `$XDG_STATE_HOME/hunk-review/log/` に置き、起こしたコマンドの名前と終わりのコードだけを残す。

## 8. LSP

### クライアント

- gpui-kit には LSP のクライアントが無いので、自前で作る。`lsp-types`(gpui-kit も使っている 0.97)と、標準入出力の `Content-Length` の枠を読み書きする小さな層で足りる。要る要求は `initialize`・`initialized`・`textDocument/didOpen`・`textDocument/definition`・`textDocument/hover`・`shutdown`・`exit` から始める。
- 1つの PR の worktree につき、言語ごとに1つのサーバーを起こす。`rootUri` は worktree。
- `Editor`(PR の外のタブ)には `DefinitionProvider`・`HoverProvider` として、差分の部品(PR のファイルのタブ)には「押した位置(行と UTF-16 の桁)→ definition」の口としてつなぐ。差分の部品の行は head の側の行だけをジャンプの元にする(消した行は base の版なので、ジャンプしない)。

### 言語サーバーの起こし方

| 言語 | サーバー | 起こし方 | メモ |
|---|---|---|---|
| Ruby | ruby-lsp(推し) | `ruby-lsp` | nixpkgs に 0.26.3 がある。Gemfile があると、`.ruby-lsp/` に bundle を組んで `bundle install` を流す(下の「危うさ」) |
| Ruby | solargraph(予備) | `solargraph stdio` | nixpkgs に 0.57.0。gem を読まずに動ける範囲が広い |
| TypeScript | typescript-language-server(推し) | `typescript-language-server --stdio` | nixpkgs に 6.1.0。tsserver は、worktree の `node_modules/typescript` があればそれ、無ければ nix で入れた TypeScript 5(`typescript_5`、5.9.3)を `initializationOptions.tsserver.path` で渡す |
| TypeScript | TypeScript 7 の言語サーバー(様子見) | `tsc --lsp --stdio` | nixpkgs の `typescript` は 7.0.2(Go で書き直したもの)で、`--lsp` を持つ。tsserver は持たない |

### PATH から探すか、nix で入れるか

決めてほしいこと #6。推しは「PATH を先に、nix を予備に」。

- 探す順:設定の `[lsp.<言語>] command` → `PATH` → パッケージが後ろに足した nix のもの。
- nix のパッケージは `wrapProgram --suffix PATH` で、`git`・`gh`(要るもの)と、`ruby-lsp`・`typescript-language-server`・`typescript_5`(予備)を足す。`--suffix` なので、プロジェクトに合わせた版(rbenv・asdf・プロジェクトの devShell など)が PATH にあれば、そちらが先に当たる。
- Ruby の言語サーバーは、プロジェクトの Ruby の版と合わないと gem を読めない。nix の ruby-lsp は予備として、PATH の ruby-lsp を先にする。

```toml
[lsp.ruby]
command = ["ruby-lsp"]          # 省くと PATH から探す
[lsp.typescript]
command = ["typescript-language-server", "--stdio"]
```

### 危うさ:PR の head のコードを読ませること

決めてほしいこと #7。PR の head は、他人が書いたコードのこともある。

- ruby-lsp は、Gemfile を読んで bundle を組み、`bundle install` を流す。Gemfile は Ruby のコードなので、読むだけで中身が動く。
- typescript-language-server は、`node_modules` があれば、tsconfig に書かれた tsserver のプラグインを読み込む。
- 推し:既定では依存を入れない(`bundle install`・`npm ci` を流さない)。リポジトリごとに「信頼する」を設定に書いたときだけ、ruby-lsp の bundle の組み立てを許す。信頼していないリポジトリでは、ruby-lsp を bundle なしで起こす(`BUNDLE_GEMFILE` を空の Gemfile に向ける)か solargraph を使う。リポジトリの中のジャンプは、依存が無くても効く。

## 9. コメント(後の段。つなぎ口だけ決める)

- 付け先は、差分の部品の行の範囲(path、`LEFT`/`RIGHT`、始まりと終わりの行)。GitHub の review comment の `path`・`side`・`line`・`start_line`・`start_side` にそのまま写る。
- 書いたコメントは、まず手元の下書きに置く(`$XDG_STATE_HOME/hunk-review/drafts/…`)。「まとめて送る」で1つのレビューにして送る:`gh api -X POST repos/{owner}/{repo}/pulls/{n}/reviews --input -`(本文は標準入力で渡し、引数に載せない)。
- core に次の口だけ先に置く。中身は後の段で作る。

```rust
pub struct CommentAnchor { pub path: String, pub side: Side, pub start: u32, pub end: u32, pub commit: String }
pub struct DraftComment { pub anchor: CommentAnchor, pub body: String }

pub trait ReviewSink {
    fn submit(&self, pr: &PrRef, comments: &[DraftComment], body: &str) -> anyhow::Result<()>;
}
```

- 送ったあとの push で行がずれたときの扱い(GitHub の outdated の扱いに任せる)と、他の人のコメントを読んで出すのは、そのあとの段。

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
          # macOS:gpui-kit が runtime_shaders を付けるので、Xcode の metal は要らない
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

- `git`・`gh` は要るものなので `--prefix`、言語サーバーは予備なので `--suffix`(決めてほしいこと #6 による)。
- macOS では `.app` にまとめずに CLI として起こす(試しはそれで窓が開いた)。`.app` にするのは後の段。
- ビルドに 6〜7 分かかるので、CI では Nix のキャッシュ(magic-nix-cache など)を使う。
- README に `nix run github:shiroinock/hunk-review -- owner/repo#123` を書く。

## 11. 作る順番

| 段 | 中身 | 終わりの条件 |
|---|---|---|
| 0 | lievre の GPUI 版の土台:トークンをテーマに写す、Provider・Button・Badge・Checkbox・Kbd | lievre の側で、見本の窓が `render_to_image` で書き出せる |
| 1(最初の PR) | flake・Cargo の骨組み、`hunk-review <PR>` で PR を開き、キャッシュの clone と worktree を作り、PR のファイルを左の帯とタブで開き、ファイル全体を差分つきで出す(印なし・LSP なし)。gh の包みの設定。linux の `nix build` を CI で確かめる | 公開のリポジトリの PR を開いて、全ファイルを省略なしで見られる。`nix flake check`・`nix build` が通る |
| 2 | lievre の L1〜L5 で画面を組み直す。hunk の頭の帯と、見た印。印の保存と、push のあとの引き継ぎ | 印を付けて閉じ、開き直しても残る。push のあとに読み込み直すと、変わっていない hunk の印が残る |
| 3 | LSP:TypeScript と Ruby の定義へのジャンプ、PR の外のタブ、戻る | TS と Ruby のリポジトリで、PR のファイルからリポジトリの中の定義へ飛べて、戻れる |
| 4 | hover、下の帯(L6)、キー操作、手元の clone を使う設定、古い worktree の掃除 | 1 日の自分のレビューに使える |
| 5 | コメント:行の範囲を選んで下書きに置き、まとめて送る | 自分のリポジトリの PR にコメントが付く |

最初の PR(段 1)の範囲の案:

- 入れる:`flake.nix`・`flake.lock`・`Cargo.toml`・`Cargo.lock`、`core`(pr・repo・hunk の切り出し)と `app`(左の帯・タブ・差分の表示。gpui-kit の部品のまま)、設定の読み込みと gh の包み、`core` の試験(差分と hunk の切り出し)、README の使い方、CI での `nix build`(darwin と linux)。
- 入れない:見た印、LSP、コメント、lievre の部品(段 0 と段 2)。段 1 は gpui-kit の部品のままの仮の見た目で出し、段 2 で lievre に置き換える。
