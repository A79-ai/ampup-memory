<p align="center"><img src="../assets/logo.svg" alt="AmpUp Memory 로고" width="96" height="96"></p>

# AmpUp Memory

[![CI](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml?query=branch%3Amain)
[![License: Apache-2.0](https://img.shields.io/github/license/A79-ai/ampup-memory)](../../LICENSE)
[![Release](https://img.shields.io/github/v/release/A79-ai/ampup-memory?filter=v0.2.*&label=release&color=brightgreen)](https://github.com/A79-ai/ampup-memory/releases)
[![PyPI](https://img.shields.io/pypi/v/ampup-memory?label=PyPI%20ampup-memory&color=brightgreen)](https://pypi.org/project/ampup-memory/)
[![npm](https://img.shields.io/npm/v/ampup-memory?label=npm%20ampup-memory&color=brightgreen)](https://www.npmjs.com/package/ampup-memory)

[English](../../README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · 한국어

> 이 문서는 영어 README([6061e1a](https://github.com/A79-ai/ampup-memory/blob/6061e1a/README.md))를 번역한 것으로, 첫 화면과 빠른 시작만 옮겼습니다. 내용이 다르면 [영어판](../../README.md)을 기준으로 합니다.

코딩 에이전트는 세션마다 같은 파일을 다시 읽고 같은 실수를 반복합니다. AmpUp Memory는 지난 실행에서 효과가 있었던 방법을 학습해, 그 조언을 다음 실행에 전달합니다. 내 노트북에서 실행되고, Rust로 작성되었으며, Claude Code와 함께 쓰면 API 키를 따로 설정할 필요가 없습니다.

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

그다음 [명령어 세 개](#index-sessions)로 최근 30일간의 Claude Code 세션이 무엇을 두 번씩 읽었는지 확인해 보세요.

<p align="center"><img src="../assets/readme/learn-loop.gif" alt="지난 세션 세 개가 모두 정답에 이르기 전에 같은 두 번의 헛걸음을 합니다. AmpUp Memory는 여기서 조언 노트 하나를 학습합니다. 언제 쓰는지, 성공한 실행에서 무엇이 통했는지, 피해야 할 헛걸음은 무엇인지. 다음 세션은 그 노트를 가지고 시작해 헛걸음 없이 정답에 이릅니다." width="820"><br><sub>작동 방식: 지난 세션에서 노트 하나를 학습해 다음 세션에 전달합니다</sub></p>

**[문서](https://docs.ampup.ai/ampup-memory/overview)** · **[웹사이트](https://www.ampup.ai/ampup-memory)** ·
[빠른 시작](https://docs.ampup.ai/ampup-memory/quickstart) · [벤치마크](../../benchmarks/README.md) (모두 영어)

도움이 되셨다면 Star를 눌러 주세요. 다른 사람들이 이 프로젝트를 찾는 데 도움이 됩니다.

## 공개 벤치마크 결과

<p align="center">
  <img alt="공개 벤치마크 여섯 개에서 AmpUp Memory를 쓰지 않았을 때와 썼을 때의 정확도. ORCA-bench 6.3%에서 35.2% (+28.9). DolphinBench 46.5%에서 71.9% (+25.4, 홀드아웃). CRMArena-Pro 57.6%에서 76.7% (+19.1). ALFWorld 79.1%에서 97.8% (+18.7). SWE-ContextBench 27.6%에서 30.6% (+3.0). τ²-bench banking 27.8%에서 30.9% (+3.1, 오차 범위 내)." src="../../benchmarks/results.svg" width="860">
</p>

- **ORCA-bench**: 근본 원인 정확도 6.3% → 35.2% (**+28.9**%p, 95% CI [+20.4, +37.5]), 작업당 비용 26.3% 절감
  (Claude Haiku 5.5, 454회 실행에서 학습한 조언).
- **CRMArena-Pro**: CRM 질문 정답률 57.6% → 76.7% (**+19.1**%p, 95% CI [+14.5, +23.9]), 질문당 비용 49.6% 절감
  (Claude Haiku 5.5와 SQL, 660회 실행에서 학습한 조언).
- **DolphinBench**: 어시스턴트 요청 처리 정확도 46.5% → 71.9% (**+25.4**%p, 95% CI [+19.7, +31.1]), 홀드아웃한 테스트
  요청에서 측정. 작업당 비용은 $0.0096로, 비교 대상의 $0.00722보다 높습니다 (Claude Haiku 5.5, 180회 실행에서 학습한 조언).
- **회상 엔진이 아닙니다**: 대화에서 사실 하나를 다시 찾아내려는 것이 아니라, 실행을 거듭할수록 나아지도록 만들어졌습니다. LoCoMo와
  LongMemEval에서는 Mem0의 점수가 더 높습니다 ([이유](../../README.md#how-it-compares)).

각 결과의 방법, 신뢰 구간, 작업별 점수, 실행에 쓴 하네스는 [benchmarks](../../benchmarks/README.md)(영어)에 있습니다.

## 빠른 시작

### 1. 설치

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

`ampup-memory`(서버와 CLI)와 `ampup-memory-client`(에이전트 쪽)가 `~/.local/bin`에 설치됩니다. macOS 13.4 이상(Apple
Silicon 또는 Intel)과 glibc 2.39 이상의 Linux(Ubuntu 24.04, Debian 13 이상)에서 실행됩니다. Windows를 비롯한 다른 설치
방법은 [영어 README](../../README.md#other-ways-to-install)를 참고하세요.

<a id="index-sessions"></a>

### 2. Claude Code 세션을 인덱싱하고 UI 열기

Claude Code를 쓰고 있다면 최근 30일간의 세션이 이미 노트북에 있습니다. 명령어 세 개로 이를 브라우저에서 열어 볼 수 있는 메모리로 바꿀 수 있습니다.

```bash
# 이 컴퓨터에서 메모리를 시작합니다. AMPUP_MEMORY_LLM=claude로 설정하면 로그인된
# Claude Code를 통해 모델을 호출하므로 API 키를 설정할 필요가 없습니다.
AMPUP_MEMORY_LLM=claude ampup-memory serve --local --background   # 데이터는 ~/.ampup-memory에 저장

# Claude Code 세션 인덱싱 (~/.claude/projects, 최근 30일)
ampup-memory-client index --estimate   # 세션 수와 토큰 수만 추정하고, 아무것도 바꾸지 않습니다
ampup-memory-client index --open       # 세션을 보내고, 브라우저에서 Memory Replay를 엽니다

# UI 열기
ampup-memory studio                    # http://127.0.0.1:8080/studio/ 를 엽니다
```

**UI는 Studio이며, 주소는 <http://127.0.0.1:8080/studio/>입니다.** 로컬 서버가 직접 제공하므로 따로 설치하거나 로그인할 것이 없습니다.

`index --open`은 **Memory Replay**를 엽니다. 세션이 반복한 조회, 그로 인해 낭비된 토큰, 그리고 사용자의 수정에서 얻은 조언을 보여 줍니다.

Studio에서는:

- **Facts**: 메모리가 세션에서 학습한 사실을, 각 사실이 무엇에 관한 것인지에 따라 묶어 보여 줍니다.
- **Search → Look up**: 코드나 결정 사항에 대해 물으면 에이전트가 받는 것과 같은 사실을, 출처 세션 링크와 함께 받습니다.
- **Traces**: 모든 세션과 각 세션이 받은 조언.

<p align="center"><img src="../assets/readme/studio-facts.png" alt="Studio의 Facts 페이지. billing deploy 엔티티에 사실 두 개가 있고, 각각 출처 노트를 인용합니다" width="760"><br><sub>Studio의 Facts 페이지(샘플 데이터)</sub></p>

검색은 세션을 가져오자마자 쓸 수 있습니다. 사실은 백그라운드에서 추출되며, 처음 몇 개는 몇 분 안에 나타나지만 한 달 치 세션 전체는 더 오래 걸립니다. **조언(Advice)** 은 메모리가 지난 결과에서 학습해야 하므로 가장 마지막에 나옵니다.

메모리는 내 컴퓨터의 `~/.ampup-memory`에 저장됩니다. 세션을 보내기 전에 비밀 값처럼 보이는 문자열은 가려지고, 모델 호출도 내 Claude Code를 거칩니다.

### 3. 계속 학습하게 하기

Claude Code 플러그인을 설치하면 새 세션마다 시작할 때 조언을 요청하고, 끝날 때 메모리에 배운 것을 남깁니다.

```text
/plugin marketplace add A79-ai/ampup-memory
/plugin install ampup-memory@ampup-memory
```

Claude 데스크톱 앱에서는 `/plugin`이 플러그인 설정을 엽니다. 거기서 **Add** → **Add marketplace**를 누르고
`https://github.com/A79-ai/ampup-memory`를 붙여 넣은 뒤 **AmpUp Memory**를 설치하세요. 플러그인이 있으면
`/ampup-memory:index`가 인덱싱 단계를 대신 실행합니다. 8080 포트에서 아무것도 실행 중이 아니면 플러그인이 로컬 서버를 직접
시작합니다(`AMPUP_MEMORY_AUTOSTART=0`으로 끌 수 있습니다). 다른 에이전트는 [coding agents](https://docs.ampup.ai/ampup-memory/coding-agents)(영어)를 참고하세요.

Cursor나 VS Code에서는 클릭 한 번으로 실행 중인 서버의 MCP 도구를 추가할 수 있습니다([호스팅 서버와 훅 설정](https://docs.ampup.ai/ampup-memory/coding-agents#cursor-and-vs-code-in-one-click)).

[![Add to Cursor](https://cursor.com/deeplink/mcp-install-dark.svg)](https://cursor.com/en/install-mcp?name=ampup-memory&config=eyJ1cmwiOiJodHRwOi8vMTI3LjAuMC4xOjgwODAvbWNwIn0%3D)
[![Add to VS Code](https://img.shields.io/badge/VS_Code-Add_AmpUp_Memory-0098FF?logo=visualstudiocode&logoColor=white)](https://vscode.dev/redirect/mcp/install?name=ampup-memory&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22http%3A%2F%2F127.0.0.1%3A8080%2Fmcp%22%7D)

터미널을 열어 두지 않아도 서버가 계속 돌게 하려면 백그라운드 서비스로 설치하세요(macOS에서는 LaunchAgent, Linux에서는 systemd 사용자 유닛).

```bash
AMPUP_MEMORY_LLM=claude ampup-memory service install   # 지금 시작하고, 로그인할 때와 멈췄을 때도 시작합니다
ampup-memory service status                            # 그 밖에 logs, restart, uninstall (데이터는 남습니다)
```

아무것도 직접 실행하고 싶지 않다면 [호스팅 AmpUp Memory](https://memory.ampup.ai/?utm_source=github&utm_medium=readme&utm_content=ko)는
플러그인만 있으면 되고, Starter 요금제는 30일 동안 무료입니다([호스팅 빠른 시작](https://docs.ampup.ai/ampup-memory/quickstart#hosted)).

## 더 보기(영어)

- [작동 방식](../../README.md#how-it-works): 학습 루프 다이어그램
- [화면](../../README.md#see-it): Studio의 Advice, Traces, Skills 페이지
- [왜 AmpUp Memory인가](../../README.md#why-ampup-memory): `CLAUDE.md`, RAG, 사실 메모리(Mem0, Zep)와의 비교
- [코드에서 쓰기](../../README.md#use-it-from-code): HTTP API, Python 클라이언트, 오프라인 사용
- [업무 데이터 연결](../../README.md#connect-your-work): git, GitHub, Linear, Sentry, Slack
- [비교](../../README.md#how-it-compares): 같은 벤치마크에서 Mem0, OpenViking과 비교
- [문서](https://docs.ampup.ai/ampup-memory/overview) · [기여 방법](../../.github/CONTRIBUTING.md)

번역이 틀렸거나 어색한 부분이 있으면 issue나 PR로 알려 주세요.

## 라이선스

Apache-2.0. [LICENSE](../../LICENSE)를 참고하세요.
