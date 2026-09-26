# devcontainer / WSL2 ハング調査（2026-09-26）

## 結論と調査範囲

「worktree 内の Rust キャッシュを Docker が同期してハングする」という経路は、現在の配置からは確認できなかった。一方、以前導入した専用 Cargo volume が Codex の通常実行では読み取り専用となり、作業別の `/tmp` キャッシュに迂回する運用は確認できた。キャッシュの重複、並列検証、CPU・メモリ制限なしの組合せによるビルド時の資源競合を優先して切り分ける。

ユーザー申告は「Issue の修正後のテストなどで発生したと思われ、`wsl --shutdown` で一時復旧する」。障害時刻と再起動前のメモリ・I/O 計測がないため、OOM、swap 過多、I/O 停滞のいずれかを直接原因と確定したものではない。

基点は `main` の `bb7f324`。2026-09-26 03:02 UTC 以降に、Git 履歴、設計・対応記録、既存 worktree、Cargo metadata、mount、Docker inspect、cgroup、カーネルログ、VS Code server ログ、関連するローカル作業履歴を読んだ。Cargo metadata は `--offline --no-deps` のみとし、再現用ビルドやテスト、キャッシュ削除、コンテナ再作成、設定変更は実施していない。

## 過去の対策

2026-05-23 の [調査メモ](./RESEARCH_NOTES.md) と commit `444a909`（`chore: lighten devcontainer setup`）に記録がある。

- 当時 `src-tauri/target` が約7.0 GB、うち `debug/deps` 4.3 GB、incremental 883 MB、release dependencies 1.2 GB。メモリ・ディスク容量の枯渇は観測していなかった。大量の成果物と I/O は原因候補であり、Docker の同期が実証された記録ではない。
- `CARGO_TARGET_DIR=/home/vscode/.cargo-target/rice` と named volume `rice-cargo-target` を導入し、Cargo 成果物を workspace 外へ移した。
- rust-analyzer の専用 target directory を設定。cache priming 無効、allTargets 無効、checkOnSave 無効、watcher 除外も現在まで残っている。
- setup 時の既存 Codex CLI 再インストールを抑制し、pnpm に `--prefer-offline` を追加。廃止済み GUI port forwarding を削除した。
- 古い `src-tauri/target` は自動削除しなかった。現在も残る。

## 現在の配置と容量

調査開始時の worktree は main と追加11件。追加分はすべて `/tmp/Rice-xwitch-comment-viewer-issue-*` または `/tmp/rice-worktrees/*` にあり、それらの `target` / `src-tauri/target` は存在しなかった。今回の調査記録用 worktree はこの集計に含めない。

各 worktree の `cargo metadata --offline --no-deps --format-version 1 --manifest-path …/src-tauri/Cargo.toml` は、現在の環境では共通の `/home/vscode/.cargo-target/rice` を返した。ただし、過去のコマンドごとの環境変数上書きを表すものではない。

| 保存先 | 実測容量（GiB） | 配置 |
| --- | ---: | --- |
| `/tmp` 直下の target 名を含むキャッシュ41個 | 147.55 | コンテナの overlay2 書き込み領域 |
| `/home/vscode/.cargo-target/rice` | 30.42 | `rice-cargo-target` named volume |
| main の `src-tauri/target` | 10.61 | WSL ext4 上の workspace bind mount |
| 上記合計 | 188.58 | Docker image / BuildKit cache 等は含まない |

容量は対象を絞った `du -sx --block-size=1` の割当量であり、Windows 上の VHDX の占有量や RAM 使用量ではない。`/tmp` の最大例は `rice-issue-65-cargo-target` の8.56 GiB。各キャッシュの存在だけで現在の I/O 負荷やハングは証明できない。

workspace の実体は `/home/happo31/dev/Rice-xwitch-comment-viewer` の ext4 bind mount。Windows の `/mnt/c` / NTFS 経由ではなく、Docker が workspace を常時コピー同期する構成も確認していない。`/tmp` は tmpfs ではない。workspace、volume、overlay の実体はいずれも同じ WSL 側ストレージを使うため、workspace 外への移動でディスク帯域まで分離されるわけではない。

`.dockerignore` は default-deny allowlist であり、通常の root build context に `src-tauri/target` や worktree は含まれない。VS Code の実設定にも `**/src-tauri/target/**` の watcher 除外が残っていた。

## 専用 volume が使われなくなる経路

Docker inspect 上では `rice-cargo-target` は `RW: true`。しかし今回の通常の Codex コマンド実行では同じ mount が `ro` として見えており、書き込み許可範囲は workspace と `/tmp`。volume の UNIX 所有者も `vscode` で、Docker 側の read-only 設定や所有者不一致とは区別が必要。

過去の実行記録でも次の連続が確認できた。

1. 2026-09-20 16:45:00 UTC、Issue #65 の `cargo test` が `/home/vscode/.cargo-target/rice/debug/.cargo-build-lock` の `Read-only file system (os error 30)` で失敗。
2. 16:45:06 UTC、`CARGO_TARGET_DIR=/tmp/rice-issue-65-cargo-target cargo test …` へ切り替え。
3. 以後の検証でも同じ `/tmp` 出力先を継続。9月23日の別 Issue の検証でも利用されていた。

根拠はローカル履歴 `~/.codex/sessions/2026/09/20/rollout-2026-09-20T16-36-08-01a0bfac-cdb3-79c2-8785-da917fadae6a.jsonl`。同種の volume 書き込み失敗は複数の作業で見つかった。機密を含み得る履歴の原本はリポジトリにコピーしていない。

以前の対策は環境変数と mount には残っているが、Codex の書き込み許可範囲との整合が取れていない。別 target を増やすと依存のコンパイルと保存が重複し、共通 target の Cargo lock による競合抑制も働かなくなる。

## 並列検証と実行環境

- WSL に見える CPU は24、メモリは約31 GiB、swap は8 GiB。`CARGO_BUILD_JOBS`、Cargo の `build.jobs` 設定は確認できなかった。Cargo は既定では利用可能な CPU 数に応じてコンパイルを並列化するため、target を分けた複数プロセスの同時実行に注意が必要。
- devcontainer の Docker `Memory` / `MemorySwap` / `NanoCpus` / `CpuQuota` は0、cgroup の `memory.max` / `cpu.max` も上限なし。WSL VM の上限とは別にコンテナ内の負荷を制限する設定がない。
- Vitest は `vitest run` で、リポジトリに worker 数の指定がない。Rust ビルド、Rust テスト内のスレッド、Vitest worker はそれぞれ別に増え得る。
- 2026-09-23 18:38:54 UTC に親作業が Issue #93 の Rust テストを開始。18:39:36 に frontend の install/test/build も開始し、18:40:20 に Issue #102 の担当が JS 検査、frontend test/build、Rust test を `Promise.all` で同時開始していた。複数検証の重なりは事実だが、これはユーザーが申告したハングの正確な発生時刻と対応付けられていない。#102 の記録には Rust 115件・frontend203件の成功も残っている。
- devcontainer は2026-07-12作成、2026-09-26 02:57:18 UTC再起動。現在の JSON は通常開発から Docker feature 等を分離済みだが、実コンテナには古い Docker outside Docker、Node/Rust feature、Docker socket mount が残っている。設定ファイル更新だけでは実環境は更新されていない。
- release / windows-bouyomi / ssh-agent の各 profile には通常 profile の Cargo target volume / `CARGO_TARGET_DIR` / rust-analyzer 軽量化設定が定義されていない。切替時の再発経路になり得るが、今回の実コンテナは通常 profile の volume を持っている。
- `setup.sh` の volume 全体への `chown -R` は30 GiB規模のキャッシュで作成時の I/O を増やし得る。ただし postCreate 処理なので通常の修正後テストの直接原因候補としては優先度が低い。

## ログで分かったことと限界

調査時は WSL 起動後約5分。メモリ available 約28 GiB、swap 使用0、対象ファイルシステムは約477 GiB使用 / 480 GiB空き、inode 使用8%。観測時の memory pressure と cgroup `oom` / `oom_kill` は0で、Docker の現在の `OOMKilled` も false。これは再起動前の OOM や I/O 停滞を否定する証拠ではない。

VS Code の `remoteagent.log` には、9月10日16:29、9月20日22:58、9月21日01:57 UTC の `No ptyHost heartbeat after 6 seconds` がある。応答遅延の記録ではあるが、CPU・メモリ・I/O のどれが原因かは示さない。9月23日の remoteagent log にハング原因を特定する記録はなかった。

現在の起動ログには journal の `corrupted or uncleanly shut down` と systemd 起動待ち timeout がある。正常終了しなかった可能性とは整合するが、異常終了の原因や該当障害との一致までは示さない。コンテナ内の `journalctl --list-boots` は `No journal files were found` で、前回 WSL 起動の kernel / Docker daemon ログ、Windows の物理メモリ・空きディスク・`.wslconfig` は未取得。

## 対応の優先順位（未実施）

1. 親作業と各担当を通して重い検証を同時に1件へ制限し、まず Cargo build jobs を2、Rust test threads を2、Vitest workers を2程度に抑えて通常作業を観測する。個別コマンドの上限だけでは複数プロセス全体を制御できないため、起動側でも直列化する。
2. プロジェクト用 Cargo volume の出力ディレクトリと Codex の書き込み許可範囲を合わせ、通常の実行経路から同じキャッシュを再利用できるようにする。読み取り専用エラーのたびに新しい `/tmp` target を作らない。sandbox 全体を無効化する対策にはしない。
3. 使用中プロセスと未完了作業を照合してから、不要な target だけを整理する。worktree 本体とキャッシュを一括削除しない。容量削減だけをハング解消の証明にしない。
4. 実環境と設定の差を解消する際は、先に `/tmp` の worktree にある未コミット・未保存の成果をコンテナ外へ保全する。`/tmp` は現在のコンテナの書き込み領域なので Rebuild で失われ得る。各 profile に同じキャッシュ・負荷制御方針を適用する。
5. 再発時は WSL shutdown 前の記録を集める。ホストの空き容量、メモリ、WSL kernel / Docker daemon ログを合わせ、OOM と I/O 停滞を切り分ける。shutdown 後の低負荷状態だけでは判断しない。

負荷を制限するコマンド例（出力先への書き込み権限が整った後、相互に直列で実行する）:

```sh
CARGO_BUILD_JOBS=2 cargo test --locked --manifest-path src-tauri/Cargo.toml -- --test-threads=2
pnpm exec vitest run --maxWorkers=2
```

WSL ホスト側で採取する例（devcontainer 内ではなく Ubuntu 側。前回起動ログは永続 journal がある場合のみ）:

```sh
journalctl --list-boots
journalctl -k -b -1 --no-pager
journalctl -u docker -b -1 --no-pager
free -h
vmstat 1
```

再現観測時には別端末で Docker stats と `/proc/pressure/memory` / `/proc/pressure/io`、Windows 側のメモリ・ディスク使用状況も記録する。既存の失敗記録だけでは原因を確定できないため、対策の実施・再発有無の検証は調査完了と分けて追跡する。
