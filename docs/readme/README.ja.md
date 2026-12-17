<p align="center"><img src="../assets/logo.svg" alt="AmpUp Memory のロゴ" width="96" height="96"></p>

# AmpUp Memory

[![CI](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml?query=branch%3Amain)
[![License: Apache-2.0](https://img.shields.io/github/license/A79-ai/ampup-memory)](../../LICENSE)
[![Release](https://img.shields.io/github/v/release/A79-ai/ampup-memory?filter=v0.2.*&label=release&color=brightgreen)](https://github.com/A79-ai/ampup-memory/releases)
[![PyPI](https://img.shields.io/pypi/v/ampup-memory?label=PyPI%20ampup-memory&color=brightgreen)](https://pypi.org/project/ampup-memory/)
[![npm](https://img.shields.io/npm/v/ampup-memory?label=npm%20ampup-memory&color=brightgreen)](https://www.npmjs.com/package/ampup-memory)

[English](../../README.md) · [简体中文](README.zh-CN.md) · 日本語 · [한국어](README.ko.md)

> この文書は英語版 README（[6061e1a](https://github.com/A79-ai/ampup-memory/blob/6061e1a/README.md)）の翻訳で、冒頭とクイックスタートのみを訳しています。内容に食い違いがある場合は[英語版](../../README.md)が正です。

コーディングエージェントは、セッションのたびに同じファイルを読み直し、同じミスを繰り返します。AmpUp Memory は過去の実行でうまくいったやり方を学び、そのアドバイスを次の実行に渡します。手元の PC で動き、Rust で書かれていて、Claude Code と組み合わせれば API キーの設定も要りません。

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

続いて[3 つのコマンド](#index-sessions)で、直近 30 日間の Claude Code セッションが何を二度読みしていたかを確かめられます。

<p align="center"><img src="../assets/readme/learn-loop.gif" alt="過去の 3 つのセッションは、どれも正しい答えにたどり着く前に同じ 2 つの回り道をしています。AmpUp Memory はそこからアドバイスのノートを 1 つ学びます。いつ使うか、成功した実行で何がうまくいったか、避けるべき回り道は何か。次のセッションはそのノートを持って始まり、回り道をせずに正しい答えにたどり着きます。" width="820"><br><sub>仕組み：過去のセッションからノートを 1 つ学び、次のセッションに渡します</sub></p>

**[ドキュメント](https://docs.ampup.ai/ampup-memory/overview)** · **[Web サイト](https://www.ampup.ai/ampup-memory)** ·
[クイックスタート](https://docs.ampup.ai/ampup-memory/quickstart) · [ベンチマーク](../../benchmarks/README.md)（いずれも英語）

役に立ったら Star をお願いします。ほかの人が見つけやすくなります。

## 公開ベンチマークでの結果

<p align="center">
  <img alt="6 つの公開ベンチマークにおける、AmpUp Memory なしとありの正答率。ORCA-bench 6.3% から 35.2% (+28.9)。DolphinBench 46.5% から 71.9% (+25.4、ホールドアウト)。CRMArena-Pro 57.6% から 76.7% (+19.1)。ALFWorld 79.1% から 97.8% (+18.7)。SWE-ContextBench 27.6% から 30.6% (+3.0)。τ²-bench banking 27.8% から 30.9% (+3.1、誤差の範囲内)。" src="../../benchmarks/results.svg" width="860">
</p>

- **ORCA-bench**：根本原因の特定精度 6.3% → 35.2%（**+28.9** ポイント、95% CI [+20.4, +37.5]）、タスクあたりのコストは
  26.3% 減（Claude Haiku 5.5、454 回の実行から学んだアドバイス）。
- **CRMArena-Pro**：CRM に関する質問の正答率 57.6% → 76.7%（**+19.1** ポイント、95% CI [+14.5, +23.9]）、質問あたりのコストは
  49.6% 減（Claude Haiku 5.5 と SQL、660 回の実行から学んだアドバイス）。
- **DolphinBench**：アシスタントへの依頼を正しくこなせた割合 46.5% → 71.9%（**+25.4** ポイント、95% CI [+19.7, +31.1]）、
  ホールドアウトしたテスト依頼で測定。タスクあたりのコストは $0.0096 で、比較対象の $0.00722 より高くなります（Claude Haiku
  5.5、180 回の実行から学んだアドバイス）。
- **想起エンジンではありません**：会話から 1 つの事実を思い出すためではなく、実行を重ねるごとに良くなるために作られています。LoCoMo と
  LongMemEval では Mem0 のほうがスコアが上です（[理由](../../README.md#how-it-compares)）。

各結果の手法、信頼区間、タスクごとのスコア、実行したハーネスは [benchmarks](../../benchmarks/README.md)（英語）にあります。

## クイックスタート

### 1. インストール

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

`ampup-memory`（サーバーと CLI）と `ampup-memory-client`（エージェント側）が `~/.local/bin` に入ります。対応環境は macOS 13.4
以降（Apple Silicon または Intel）と、glibc 2.39 以降の Linux（Ubuntu 24.04、Debian 13 以降）です。Windows を含むほかの
インストール方法は[英語版 README](../../README.md#other-ways-to-install) を参照してください。

<a id="index-sessions"></a>

### 2. Claude Code のセッションをインデックスして UI を開く

Claude Code を使っていれば、直近 30 日間のセッションはすでに手元の PC にあります。3 つのコマンドで、それをブラウザで開けるメモリに変えられます。

```bash
# この PC でメモリを起動します。AMPUP_MEMORY_LLM=claude にすると、ログイン済みの
# Claude Code 経由でモデルを呼ぶので、API キーの設定は要りません。
AMPUP_MEMORY_LLM=claude ampup-memory serve --local --background   # データは ~/.ampup-memory に保存

# Claude Code のセッションをインデックス（~/.claude/projects、直近 30 日間）
ampup-memory-client index --estimate   # 対象のセッション数とトークン数を見積もるだけで、何も変更しません
ampup-memory-client index --open       # セッションを送り、ブラウザで Memory Replay を開きます

# UI を開く
ampup-memory studio                    # http://127.0.0.1:8080/studio/ を開きます
```

**UI は Studio で、<http://127.0.0.1:8080/studio/> にあります。** ローカルサーバーが配信するので、ほかにインストールやログインは要りません。

`index --open` で **Memory Replay** が開きます。セッションが繰り返した調べもの、それで無駄になったトークン、あなたの修正から導いたアドバイスが表示されます。

Studio では次のものが見られます。

- **Facts**：メモリがセッションから学んだ事実。それぞれ何についての事実かでまとめられています。
- **Search → Look up**：コードや決定事項について質問すると、エージェントが受け取るのと同じ事実が、元のセッションへのリンク付きで返ってきます。
- **Traces**：すべてのセッションと、それぞれに渡されたアドバイス。

<p align="center"><img src="../assets/readme/studio-facts.png" alt="Studio の Facts ページ。billing deploy というエンティティに 2 つの事実があり、それぞれ元のノートを引用しています" width="760"><br><sub>Studio の Facts ページ（サンプルデータ）</sub></p>

検索はセッションを取り込んだ直後から使えます。事実の抽出はバックグラウンドで進み、最初のものは数分で現れますが、1 か月分のセッションすべてにはもっと時間がかかります。**アドバイス（Advice）** は最後で、メモリが過去の結果から学ぶのを待ちます。

メモリは手元の PC の `~/.ampup-memory` に保存されます。セッションを送る前に、シークレットらしき文字列は伏せ字にされ、モデルの呼び出しもあなた自身の Claude Code を通ります。

### 3. 学び続けるようにする

Claude Code のプラグインを入れると、新しいセッションは始まるときにアドバイスを求め、終わるときにメモリへ学びを渡します。

```text
/plugin marketplace add A79-ai/ampup-memory
/plugin install ampup-memory@ampup-memory
```

Claude のデスクトップアプリでは `/plugin` でプラグイン設定が開きます。**Add** → **Add marketplace** で
`https://github.com/A79-ai/ampup-memory` を貼り付け、**AmpUp Memory** をインストールしてください。プラグインがあれば
`/ampup-memory:index` がインデックスの手順を代わりに実行します。ポート 8080 で何も動いていなければ、プラグインがローカルサーバーを自動で起動します（`AMPUP_MEMORY_AUTOSTART=0`
で無効化）。ほかのエージェントについては [coding agents](https://docs.ampup.ai/ampup-memory/coding-agents)（英語）を参照してください。

Cursor や VS Code なら、ワンクリックで起動中のサーバーの MCP ツールを追加できます（[ホスト版サーバーとフックの設定](https://docs.ampup.ai/ampup-memory/coding-agents#cursor-and-vs-code-in-one-click)）。

[![Add to Cursor](https://cursor.com/deeplink/mcp-install-dark.svg)](https://cursor.com/en/install-mcp?name=ampup-memory&config=eyJ1cmwiOiJodHRwOi8vMTI3LjAuMC4xOjgwODAvbWNwIn0%3D)
[![Add to VS Code](https://img.shields.io/badge/VS_Code-Add_AmpUp_Memory-0098FF?logo=visualstudiocode&logoColor=white)](https://vscode.dev/redirect/mcp/install?name=ampup-memory&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22http%3A%2F%2F127.0.0.1%3A8080%2Fmcp%22%7D)

ターミナルを開いていなくてもサーバーを動かし続けたいときは、バックグラウンドサービスとしてインストールします（macOS では LaunchAgent、Linux では systemd のユーザーユニット）。

```bash
AMPUP_MEMORY_LLM=claude ampup-memory service install   # すぐに起動し、ログイン時と停止時にも起動します
ampup-memory service status                            # ほかに logs、restart、uninstall（データは残ります）
```

何も動かしたくない場合は、[ホスト版 AmpUp Memory](https://memory.ampup.ai/?utm_source=github&utm_medium=readme&utm_content=ja)
ならプラグインだけで使えます。Starter プランは 30 日間無料です（[ホスト版のクイックスタート](https://docs.ampup.ai/ampup-memory/quickstart#hosted)）。

## その他（英語）

- [仕組み](../../README.md#how-it-works)：学習ループの図
- [画面](../../README.md#see-it)：Studio の Advice、Traces、Skills ページ
- [AmpUp Memory を選ぶ理由](../../README.md#why-ampup-memory)：`CLAUDE.md`、RAG、事実メモリ（Mem0、Zep）との比較
- [コードから使う](../../README.md#use-it-from-code)：HTTP API、Python クライアント、オフラインでの利用
- [仕事のデータをつなぐ](../../README.md#connect-your-work)：git、GitHub、Linear、Sentry、Slack
- [比較](../../README.md#how-it-compares)：同じベンチマークでの Mem0、OpenViking との比較
- [ドキュメント](https://docs.ampup.ai/ampup-memory/overview) · [コントリビュートの方法](../../.github/CONTRIBUTING.md)

訳の誤りや不自然な表現に気づいたら、issue か PR で教えてください。

## ライセンス

Apache-2.0。[LICENSE](../../LICENSE) を参照してください。
