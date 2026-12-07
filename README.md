# hunk-review

GitHub の Pull Request を、手元で自分がレビューするための軽量なデスクトップアプリ。GPUI と [lievre](https://github.com/shiroinock/lievre) の部品で作る。設計は [docs/design.md](docs/design.md)。

PR の全ファイルを省略せずに差分で読み、hunk ごとに見た印を付けられる。見せ方は1列と左右を切り替えられる。キーで hunk を送り、定義へのジャンプと hover を、キャレットの位置から使える。手元の clone から object を借りる設定と、古い worktree の掃除もある。

レビューのスレッドは年表と Threads に並ぶ。差分に出せるものはアンカーの終わりの行の下に表示し、埋もれたコメントは書いた版と表示中の版の断面で読める。解決済みのスレッドは畳んで表示する。Resolve と Unresolve は GitHub のスレッドに反映される。

## 使い方

```sh
nix run github:shiroinock/hunk-review -- owner/repo#123
nix run github:shiroinock/hunk-review -- https://github.com/owner/repo/pull/123
nix run github:shiroinock/hunk-review -- 123            # 手元の clone の中で(origin の PR)
```

- `--theme system|paper|ink`:外観。既定は OS に従う(開いたまま切り替わる)。
- `hunk-review --clean [--dry-run]` で、窓を開かずに古い worktree・印・ref を掃除する。`--dry-run` は候補と理由を表示する。
- PR の情報は `gh pr view` で取る。gh にログインしておく(`gh auth login`)。
- 中身は手元の git で読む。キャッシュの clone と PR ごとの worktree を `$XDG_CACHE_HOME/hunk-review/` に作る。手元の clone を指定したときは object だけ借りる。手元には書かない。
- 差分の左の溝で hunk に見た印を付けると、ファイルの一覧とタブに進みが出る。印は `$XDG_STATE_HOME/hunk-review/marks/<host>/<owner>/<repo>/pr-<番号>.json` に保存する。`XDG_STATE_HOME` の既定は `~/.local/state`。
- push のあとに `再読込` を押すと、新しい head の差分を読み込む。開いたタブはファイルの path で引き継ぎ、スクロール位置も保つ。中身が変わっていない hunk に見た印が残る。同じ中身の hunk の数が変わったら、その hunk は見ていないに戻る。

## 設定

`$XDG_CONFIG_HOME/hunk-review/config.toml`(無ければ既定)。

```toml
[ui]
theme = "system"     # "system"・"paper"・"ink"
locale = "auto"     # 環境・OS に従う。"ja"・"en" で固定

[gh]
# gh をこのコマンドで包む(wrapper + ["gh", 引数…])。省くと gh をそのまま起こす
wrapper = ["ghtkn", "exec", "-e", "GH_TOKEN:<app>", "--"]

[git]
# git fetch の認証。"auto"(非公開のリポジトリだけ gh の包みと credential を通す)・"gh"・"none"
fetch_auth = "auto"

[comments]
refresh_minutes = 3                         # 0〜1440 分。0 で自動の読み直しを止める

[clones]
"github.com/owner/repo" = "~/git/repo"       # ~ と $HOME を展開。絶対 path が要る

[cleanup]
unused_days = 30                            # 0 で未使用の日数による掃除を無効にする
closed = true                               # 終了・マージ済みの PR は最終使用から1日で掃除

[trust]
# 信頼したリポジトリだけ、Ruby の言語サーバーと worktree の node_modules の tsserver を許す
repos = ["github.com/owner/repo"]

[lsp.ruby]
command = ["ruby-lsp"]                       # 省くと PATH から探す
[lsp.typescript]
command = ["typescript-language-server", "--stdio"]
# tsserver = "/abs/path/to/tsserver.js"      # 省くと nix の wrapper が入れる typescript_5
```

- アプリは GitHub のトークンを読まず、引数にも入れない。ログ(`$XDG_STATE_HOME/hunk-review/log/`)には、コマンドの名前と終わりのコード、worktree・印・ref の掃除や手元の clone の利用結果を残す。
- git・gh は、シェルを通さず、掃除した `PATH`(相対・空の項目と、キャッシュの中を除く)から探した絶対の path で起こす。fetch のほかの git は利用者の設定を切り、PR の `.gitattributes` を読まない。
- 手元の clone の `origin` は URL にあるホスト名で照合する。`~/.ssh/config` の `Host` 別名は展開しないため、別名のまま照合できなければその clone は使わない。
- 手元の clone の指定を外したり替えたりしても、以前の alternates の行は残る。借用済みのキャッシュで指定先の検証に失敗したときや、「手元の clone の object が無い」と出たときは、該当する窓を閉じ、標準エラーに出る `$XDG_CACHE_HOME/hunk-review/repos/<host>/<owner>/<repo>.git` と `$XDG_CACHE_HOME/hunk-review/worktrees/<host>/<owner>/<repo>/` を両方消す。次に PR を開くと取り直す。

## LSP

- head 側の文字にポインタを 300 ms 止めると hover が出る。その言語の状態が `ruby-lsp ✓` または `ts-ls ✓` のときだけ問い合わせる。
- 段 4 では、ポインタ hover の高さが 320 px を超えると残りを読めない。
- 信頼していないリポジトリでは、Ruby の言語サーバーを起こさない(`ruby-lsp off`)。TypeScript は worktree の外の tsserver で起こす。
- `[trust] repos` のリポジトリでも、フォークからの PR と、依存の定義(`Gemfile`・`package.json`・lock・`tsconfig*.json` など)を変える PR は信頼しない。信頼したときだけ `npm ci --ignore-scripts` を流す。
- 試験は `cargo test --workspace` に入っていて、`typescript-language-server` と `HUNK_REVIEW_TSSERVER` があれば実のサーバーで定義へのジャンプも確かめる(`nix build`・`nix develop` では有る。ネットは使わない)。

### 段3 の確かめ(手元)

GitHub の小さな公開リポジトリに、定義を呼ぶ行を変えた PR を用意する。定義を置くファイルも変えた PR と、呼ぶ側だけを変えた PR があると、タブの振り分けを両方確かめられる。

1. TypeScript の PR を `hunk-review owner/repo#123` で開く。呼び出しを ⌘(Linux は Ctrl)を押しながらクリックするか、クリックして F12 を押す。PR で変えた定義なら該当タブへ、変えていない定義なら「PR 外」タブへ移り、定義の行が見えることを確かめる。戻るボタンまたは Ctrl+- で元のタブと行へ戻る。左右表示では右側から試す。依存先へのジャンプも試す場合は、信頼したリポジトリの base に `package.json` と lock を置き、PR では両方をそのままにする。worktree の `node_modules` の定義が「PR 外」で開くことを確かめる。
2. Ruby の PR は同じリポジトリのブランチから作り、base の `Gemfile` と lock をそのままにする。下の帯の「信頼する」から「許す」を押すか、`${XDG_STATE_HOME:-$HOME/.local/state}/hunk-review/trusted-repos` に `github.com/owner/repo` を小文字で1行足してから開く。Ruby の差分を表示し、`ruby-lsp ✓` と定義へのジャンプを確認する。bundle の組み立ては `ps -ax -o pid,ppid,command` と worktree の `ls -la .ruby-lsp` で確認できる。
3. 新しい worktree を使い、信頼していないリポジトリの PR、信頼したリポジトリへのフォークの PR、信頼したリポジトリで `Gemfile` などを変える PR をそれぞれ開く。Ruby の差分を開いても `ruby-lsp off` のままで、後の2件には「フォーク」「依存を変更」が付く。表示直後から別の端末で `ps -ax -o pid,ppid,command` を繰り返し見て、対象の `ruby-lsp` や `bundle install` が起きず、worktree の `.ruby-lsp` が作られないことを確かめる。

worktree は `${XDG_CACHE_HOME:-$HOME/.cache}/hunk-review/worktrees` の下にある。これらの手順には GitHub や依存の取得先への接続が要るため、`nix flake check` には入れない。

窓なしの確かめ(実物の言語サーバーで、完了の条件を試験で見る):`ruby-lsp`・`ruby`・`bundle`・`typescript-language-server` と、`HUNK_REVIEW_TSSERVER`(`tsserver.js` の path)を PATH と環境に置いて(`nix develop` には `typescript-language-server`・tsserver・nodejs が入っている。ruby・bundle はシステムのものを、ruby-lsp は `nix shell nixpkgs#ruby-lsp` などで足す)`cargo test -p hunk-review-core --test lsp --test lsp_real` と `cargo test -p hunk-review a_press_jumps`(戻る履歴は `history` の単体の試験)。道具が無いと skip する(`nix build` の中では Ruby の `lsp_real` が skip、TypeScript の試験は走る)。信頼した Ruby の試験は、ruby-lsp が自分の bundle を組むので、手元の gem home を使う(ruby-lsp は `BUNDLE_*` を外して起こされる)。`lsp_real` は、信頼しない・フォーク・依存の定義や ruby-lsp の add-on を変える PR・push で変えたときに、`ruby-lsp` が一度も起きず(PATH の先頭の記録つきの shim)、hunk-review が `bundle` を呼ばず、`.ruby-lsp/` も作られず、worktree の add-on が読まれないこと(信頼したときは読まれる対照つき)を見る。ruby-lsp が自分で流す `bundle install` は絶対パスで呼ばれるので shim には映らず、起きていないことは `ruby-lsp` の起動の記録と `.ruby-lsp/` が無いことで示す。

### 限界

- symlink の下にある PR ファイルへの定義ジャンプは、実体のパスで判定するため PR 外のタブで開くことがある。
- UTF-8 でないパス名は、定義ジャンプで PR のファイルとして照合できないことがある。

## キー操作

Linux では `⌃` は `Ctrl`。

| キー | 動き |
| --- | --- |
| `j` / `k` | 次・前の hunk。端では次・前の PR のファイルへ |
| `]` / `[` | 次・前の PR のファイルの最初の hunk へ |
| `n` | 次の未確認 hunk。最後から最初へ回り、すべて見ていれば `済` |
| `Space` | いまの hunk の見た印を切り替える |
| ← → ↑ ↓ / `w` / `b` | キャレットを字・行・語で動かす。head 側の行を渡る |
| `F12` | キャレットの位置の定義へ |
| `K` | キャレットの位置の hover |
| `⌃-` | 定義へ飛ぶ前のタブと行へ戻る |
| `v` | 1列と左右の表示を切り替える |
| `o` | 描けない(`buried`)コメントの、書いた版 → いまの版の断面を開く。`⌃-` で戻る |
| `a` | 選んだ行、キャレットの行、いまの hunk の順に付け先を選んでコメントを書く |
| `⌘Enter`（Linux は `Ctrl+Enter`） | コメントを下書きに追加する、または送信の確認でレビューを送る |
| `Tab` / `Shift+Tab`、`Enter` | ボタンを前後に渡り、フォーカス中のボタンを押す |
| `Esc` | 入力を取り消す。入力欄がなければ hover と操作結果の帯を消す |
| `⌃Tab` / `⌃⇧Tab` | 左の一覧の順で、開いているタブを前後に切り替える |
| `⌃W` | PR 外のタブを閉じる |

## ファーストパイロット

自分の小さな公開 PR を使う。変更したファイルが2つ以上あり、変更していないファイルの関数を呼ぶ行が差分にあると、一通り試せる。設定ファイルは無くてよい。

1. `hunk-review owner/repo#123` で開く(gh にログインしておく)。
2. `j` / `k` で hunk を送り、`n` で未確認の hunk へ進む。`Space` で見た印を付け、同じ hunk に留まることを確かめる。
3. 矢印と `w` / `b` で呼び出しへ移動する。`F12` で定義へ飛び、`K` で hover を開く。`⌃-` で元のタブと行へ戻る。
4. `v` で左右に切り替え、`]` / `[` で隣の PR ファイルへ移る。`⌃Tab` / `⌃⇧Tab` で開いているタブを巡り、PR 外のタブで `⌃W` を押す。
5. `[clones]` に手元の clone を書いて開くと、最初の fetch が手元にある分だけ短くなる(手元には書かない)。`hunk-review --clean --dry-run` で、掃除される古い worktree が出る。

窓の中で確かめること

- 呼び出しを ⌘ クリックする。Linux では Ctrl クリック。定義へ飛び、元へ戻れることを1列と左右で確かめる。
- `--features capture` で起動し、`--capture before/` と `--capture after/` で、キーで見た印を付ける前後の PNG を別々に書き出す。同じ hunk の溝とチェックを見比べる。画面収録の権限は要らない。
- 信頼のボタンと Ruby は [段3 の確かめ](#段3-の確かめ手元)の手順で試す(下の帯の「信頼する」→「許す」)。

困ったとき

- 印は `$XDG_STATE_HOME/hunk-review/marks/<host>/<owner>/<repo>/pr-<番号>.json`。窓を閉じてから消すと「見ていない」に戻る(開いたままだと、次に印を切り替えたときに書き戻される)。ログは `$XDG_STATE_HOME/hunk-review/log/`。
- キャッシュ(clone と worktree)は `$XDG_CACHE_HOME/hunk-review/` の `repos` と `worktrees`。壊れたら、窓を閉じてから消すと、次に開くとき取り直す。clone を消すと `refs/hunk-review/marks/` も消えるので、`push -f` で外れた古い head に対して「前回の版なし」が出ることがある。
- 「別の窓で開いている」は、同じ PR をもう1つの窓が開いている(または掃除中)。閉じて開き直す。
- 手元の clone を借りたあと「手元の clone の object が無い」と出たら、窓を閉じて `repos/<host>/<owner>/<repo>.git` と `worktrees/<host>/<owner>/<repo>/` の両方を消す。

既知の限り

- キャレットは行末・空行で見えない。キャレットの字が選択され、⌘C でその字がコピーされる。
- 320 px を超える hover は、後ろが読めない。

## 作る

```sh
nix build                 # 中で cargo test --workspace も流れる
nix develop -c cargo run -p hunk-review -- owner/repo#123
nix develop -c cargo run -p hunk-review --features capture -- owner/repo#123 --capture out/   # 画面を PNG に(画面収録の権限は要らない)
```

`--capture-mark 0:1` を `--capture` に添えると、0 番目のファイルの 1 番目の hunk に印を付けてから PNG を書き出す。番号は 0 始まりで、`--capture-mark` は何度でも指定できる。無いファイルや hunk の番号が混ざっていると、印を1つも書かない。最後にファイルごとの進みと PR 全体の進みを標準出力に出す。印を書き換えるのは `--capture-mark` を指定したときだけ。

`--capture-thread 0` を添えると、Threads の n 番目（0 始まり、未解決のものだけを数える）のスレッドを差分内または Since comment で開き、通常の PNG に加えて `thread-0-*.png` を書き出す。PR の読みが失敗したときは、PNG を撮る前に終了コード 2 になる。無い番号のときは、撮り終えてから終了コード 2 になる。`--capture-thread` と `--capture-compose` は 1 回だけ指定できる。

`--capture-compose 0:1` を添えると、0 番目のファイルの 1 番目の hunk で入力欄を開き、入力欄と送信の確認を追加で撮る。

## 要件

GitHub の Pull Request を、手元で自分がレビューするための軽量なデスクトップアプリの要件。

### 背景

GitHub の Web 画面や既存のエディタの PR レビュー機能では、次の要件を同時に満たせなかった。

- 差分の画面は、大きいファイルを省略したり、hunk の前後だけに切ったりする
- 「見た（viewed）」の印はファイル単位で、hunk 単位では付けられない
- ファイル全体を出す画面と、hunk ごとに印を付けられる画面が別になっている
- Web 画面では、定義へのジャンプが手元でチェックアウトしたコードほど正確に効かない

### 求めること

#### 表示

- ファイルを省略（truncate）せず、全体で描画する
- 差分は、ファイルごとにタブで開く
- タブの中で、ファイル全体を出しつつ、変わった箇所を差分として見せる

#### 見た印

- hunk 単位で「見た（viewed）」の印を付けられる
- 印はファイル全体を出しているタブの中で付けられる

#### コードの読み方

- 定義へのジャンプが、アプリの中で効く
  - PR の head を手元にチェックアウトし、言語サーバー（LSP）につなぐ
- 開いているタブを一覧できる
  - PR に含まれるファイルのタブと、定義へのジャンプで開いた PR に含まれないファイルのタブを、グループに分けて区別して見られる

#### コメント

- 差分の行を選んで溝の `+` か `a` で書く。入力欄の Add to draft（macOS は `⌘Enter`、Linux は `Ctrl+Enter`）で手元に保存する。スレッドの Reply からも返信を下書きに追加できる。書いた版で Edit・Delete を使える。
- 送信済みのコメントは、権限があれば見出しの Edit・Delete から変更できる。`Tab` で移動し、`Enter` で押す。Save または削除の確認を押すと、その場で GitHub に送る。
- ヘッダーの Draft に全版の下書き数が出る。Send を開いて Comment・Approve・Request changes を選び、必要なまとめを書いて Send を押す。送れない下書きは確かめの段から削除できる。GitHub に自分の未送信レビューがある間は、先に GitHub で送るか削除する。
- GitHub への読み書きは `gh` コマンドに任せる
- 前面の窓ではコメントと新しいコミットを定期的に確認する。更新の帯の Reload または `r` で反映する。`[comments] refresh_minutes` の既定は 3 分で、0 にすると窓に戻ったときも含めて自動確認を止める。
  定期確認は REST のコメント一覧の ETag を使うため、他の人が Resolve したりコメントを隠したりした変更は、窓に戻ったときか 15 分おき（設定間隔が長ければその間隔）の GraphQL 読み込みで拾う。
- 送れたか分からない失敗（`Unknown`）の下書きは確認待ちになり、Send の対象から外れる。再読み込み時に GitHub のコメントと自動で照合する。確認待ちの間は Approve と Request changes を止め、まとめとレビューの種類を保持する。
- 下書きは PR ごとのロックで保護する。別の窓が使っている場合は Drafts open in another window が出る。Retry でロックの取得を再試行できる。
- 送れたあとに下書きの保存だけが失敗したときは、もう 1 回保存を試す。それでも失敗すると、その窓は更新後の下書きを使うが、窓を閉じて開き直して送ると、送った下書きが二重に届く。
- GitHub Enterprise Server では、GraphQL のレビューコメントに `fullDatabaseId` がある版が必要。
- `gh` の呼び出しを、任意のコマンドで包めるようにする（例: `ghtkn exec -e GH_TOKEN:<app> -- gh ...`）
  - アプリは GitHub のトークンを持たず、画面にもログにも出さない
  - 包み方は設定で変えられる

#### その他

- 軽量であること
