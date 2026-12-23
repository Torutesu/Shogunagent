# サーバーを手動で動かす

ふだんは `shogun start` がすべて行います（[README](../README.ja.md)）。仕組みを確かめたいとき、CLI を使わずに API を呼びたいときの手順です。

## クイックスタート：出典を保存して取り出す

このローカルの例では、**合成したテキストを使い、モデルを呼ばず、ホスト型のアカウントも使いません**。認証付きの保存と取り出しができることを確かめます。サイトの図にあるような、人・プロジェクト・約束の豊かな状態を自動で抽出するものではありません。

前提：Git、Rust stable、ネイティブの C/C++ ツールチェーン、Python 3、curl。Linux では `clang` と `pkg-config` も必要です。macOS ではコマンドラインの開発者ツールが必要です。コンパイルには数 GB のディスクを見込んでください。この Rust / REST の例に Node と pnpm は要りません。

### 1. サーバーをビルドする

```sh
git clone https://github.com/Torutesu/Shogunagent.git
cd Shogunagent
cargo build --release --locked -p shogun-core \
  --features daemon-server --bin shogun-api --bin shogun-mcp
```

`CARGO_TARGET_DIR` を設定している場合は、下の `./target/release` の代わりにその `release` ディレクトリを使ってください。検証済みの Linux アーカイブがあれば、展開した `shogun-api` を代わりに使えます。その場合も、ドキュメントとクライアント用ブリッジのためにチェックアウトは残してください。

### 2. 評価用の秘密鍵を作る

リポジトリの直下で一度だけ実行します。既に `.shogun-demo` ディレクトリがあれば実行を拒み、既存の鍵を置き換えることはありません。このディレクトリは Git の対象外です。

```sh
(
  set -eu
  umask 077
  mkdir .shogun-demo
  python3 - <<'PY'
import os, secrets
for name, size in [('db.key', 32), ('api.token', 24)]:
    fd = os.open('.shogun-demo/' + name,
                 os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'w') as out:
        out.write(secrets.token_hex(size) + '\n')
PY
)
```

2 つのファイルは他人に見せないでください。暗号化されたストアを開き直すにはデータベースの鍵が必要です。鍵を置き換えても、既存のストアがリセットされたり開けるようになったりはしません。鍵やトークンを、クライアントの設定、チャット、ログ、Git に貼らないでください。

### 3. ローカルサーバーを起動する

```sh
(
  set -eu
  export SHOGUN_DB_KEY_DEMO="$(cat .shogun-demo/db.key)"
  export SHOGUN_PRINCIPAL_TOKENS="demo:$(cat .shogun-demo/api.token):website-demo"
  export SHOGUN_API_PORT=7464
  ./target/release/shogun-api \
    --multi "$PWD/.shogun-demo/principals" --key-provider env
)
```

このターミナルは動かしたままにします。API は `127.0.0.1:7464` で待ち受けます。画面のあるダッシュボードではありません。複数 principal モードでは、最初に認証付きでアクセスしたときに暗号化された `demo` ストアが作られます。環境変数の鍵プロバイダは評価用です。本番の鍵プロバイダとネットワークは[デプロイの手順](../deploy/README.md)で扱います。

### 4. 内容を保存して、取り出す

**2 つ目のターミナル**で同じリポジトリのディレクトリに入り、次を実行します。

```sh
(
  set -eu
  SHOGUN_DEMO_TOKEN="$(cat .shogun-demo/api.token)"
  curl --fail-with-body --silent --show-error \
    http://127.0.0.1:7464/v1/memory/ingest \
    -H "Authorization: Bearer $SHOGUN_DEMO_TOKEN" \
    -H 'Content-Type: application/json' \
    --data '{"source":"website-demo","actor":"agent:website-demo","thread_key":"kestrel-demo","idempotency_key":"kestrel-demo-v1","events":[{"content":"The Kestrel demo codeword is violet."}]}'
  printf '\n'
  curl --fail-with-body --silent --show-error \
    http://127.0.0.1:7464/v1/memory/recall \
    -H "Authorization: Bearer $SHOGUN_DEMO_TOKEN" \
    -H 'Content-Type: application/json' \
    --data '{"query":"Kestrel","budget_tokens":1000}'
  printf '\n'
)
```

**成功の目安**：取り込みが 1 件の挿入を報告し、recall の出典に “The Kestrel demo codeword is violet.” が含まれます。同じ取り込みをもう一度送ると、新しいイベントは挿入されず、再送として返ります。この段階で型付き状態の `items` が空なのは想定どおりです。検索できる出典の履歴と、レビュー済みの状態は別の出力です。

サーバーは Ctrl+C で止めます。保存したデータを使い続けるには、同じ鍵ファイルで手順 3 から起動し直してください。鍵の作成は繰り返さないでください。

| こう表示されたら | 確認すること |
|---|---|
| Connection refused | 1 つ目のターミナルでサーバーが動いていて、ポートが合っているか |
| Port already in use | 競合しているプロセスを止めるか、別の `SHOGUN_API_PORT` を選んで URL を合わせる |
| HTTP 401 | このサーバーを設定した秘密のトークンファイルを使っているか |
| `.shogun-demo` already exists | 元の鍵のまま再利用するか、全手順を通して別の評価用ディレクトリを使う |
| 出典は出るが、人やプロジェクトが出ない | 処理を設定する。取り込みが成功しても、抽出が終わったわけではない |

