# Contributing

Aether's own code is MIT-licensed (see `LICENSE`); vendored Slint widgets and
third-party dependencies keep their upstream licenses (see
`THIRD_PARTY_NOTICES.md` and `THIRD_PARTY_LICENSES.md`).

## Inbound license and sign-off

By submitting a pull request you agree to license your contribution under the
project's MIT license. Use the Developer Certificate of Origin 1.1 by signing
off every commit:

```bash
git commit -s -m "feat: ..."
```

The sign-off certifies that you have the right to submit the code. There is no
separate CLA; if the project later needs dual licensing, contributors will be
asked explicitly.

## Third-party code

- Do not paste code from Stack Overflow, blogs, or other projects without
  recording its license and adding the required notice.
- New dependencies must be permissively licensed. Run
  `cargo deny --workspace check` (licenses/bans/sources/advisories) before
  opening a PR.
- If you add a dependency with a NOTICE or a non-standard license text, update
  `THIRD_PARTY_NOTICES.md` and rerun the generators:

  ```bash
  python3 scripts/generate-third-party-inventory.py
  python3 scripts/generate-third-party-licenses.py
  ```

- Do not remove copyright/SPDX headers from `ui/material/**`.

## Security

Please follow `SECURITY.md` for vulnerability reports; do not open a public
issue for an exploitable problem.

## AI-assisted contributions

AI-assisted patches are welcome under the same terms. You remain responsible
for the code's correctness, licensing, and provenance, and for signing off the
commit.

## 验证口径

提交前依次跑以下三条，全部通过才算本地验证完成：

```bash
cargo fmt --all --check
cargo check --workspace
cargo test --workspace
```

- 必须跑全量：单包 `cargo test -p X` 通过不代表 workspace fmt 通过。本仓多次出现
  单包测试绿、workspace fmt 失败的情况，不要用单包结果替代全量门禁。
- `crates/aether-daemon/tests/daemon.rs` 的 e2e 会拉起真实的
  `aether-plugin-fake` / `aether-plugin-http` 进程。`cargo test --workspace`
  会构建它们；单独跑 `cargo test -p aether-daemon` 时 Cargo 不构建这两个
  workspace 成员，需先执行
  `cargo build -p aether-plugin-fake -p aether-plugin-http`。缺二进制时测试会
  显式失败并给出该命令，不再静默跳过。
- 若本机全局 `~/.cargo/config.toml` 的 `target-dir` 指向只读路径，用
  `CARGO_TARGET_DIR=<工作区内临时目录>` 覆盖；验证结束后删除该临时目录。
- 需要落地格式化时，只对自己改过的已提交文件执行
  `rustfmt --edition 2021 <file>`；不要用 `cargo fmt --all` 落地改动，以免把工作区里
  他人的未提交改动一起格式化。`cargo fmt --all --check` 是只读检查，可以放心跑。
- 安全、并发、状态机类修复须由独立验证者重跑上述门禁；不要复用实现者的自述作为
  验收依据。
- 已知 timing flaky：`aether-plugin-bt` 的 `seeds_until_the_ratio_is_reached` 偶发
  180s 超时，单独重跑通常 20–30s 通过。遇到时先单独重跑确认不是回归再判定，
  不要直接归因于自己的改动。
