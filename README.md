# kiln

CLI e servidor MCP em Rust que roda pipelines de CI/CD locais com Podman rootless no Arch Linux. Compila para Linux, faz cross-compile para Windows, assina os artefatos com minisign e entrega tudo de volta no repositório alvo.

Um binário só: o mesmo executável atende o terminal (`kiln run`, `kiln verify`, ...) e agentes de AI (`kiln mcp`, por stdio). Os targets rodam em paralelo e o log de cada target aparece ao vivo.

## Requisitos

- Linux x86_64 (Arch Linux é o alvo principal).
- `podman` rootless com o socket ativo.
- `act` (só para targets que usam `workflow`).
- `minisign` (só para assinatura).
- `/dev/kvm` (só para o engine `qemu-ssh`).

```bash
sudo pacman -S podman act minisign
systemctl --user enable --now podman.socket
```

O `kiln doctor` confere tudo isso, inclusive se o socket aceita conexão e se o Podman está em modo rootless.

## Build

```bash
cargo build --release                                       # binário glibc
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl    # binário estático
```

O `.gitignore` cobre `/target` e `/planos`.

## Primeiros passos

```bash
kiln doctor
kiln images build --target linux      # ou windows, ou all (padrão); o log do podman build sai ao vivo
kiln init --repo ./meu-app            # gera kiln.toml a partir do layout do repo (autodetecção)
kiln run --repo ./meu-app
kiln verify --repo ./meu-app
```

`kiln images build` usa os Containerfiles embutidos no binário: depois de editar `Containerfiles/*`, rode `cargo build` antes de reconstruir as imagens.

## Comandos

### `kiln run`

```
kiln run [--repo <dir>] [--target <nome>]... [--sign | --no-sign] [--workflow <arquivo>] [--json]
```

- `--repo`: repositório alvo (padrão: diretório atual). Lê `<repo>/kiln.toml`; se não existir, usa a autodetecção.
- `--target` / `-t`: repete para rodar mais de um target. Sem a opção, ou com `all`, roda todos. Os targets rodam em paralelo.
- `--sign` / `--no-sign`: liga ou desliga a assinatura minisign para todos os targets, sobrescrevendo `sign_minisign` do `kiln.toml`.
- `--workflow <arquivo>`: força o uso do `act` com esse workflow em todos os targets.
- `--json`: imprime o relatório em JSON (desliga o log ao vivo no terminal).

Os targets rodam em paralelo (`tokio::task::JoinSet`). Cada linha do log sai em `stderr` com o prefixo `[target]`; o log completo fica em `<output_dir>/last-run.log`. O manifesto é gravado assim que cada target termina, então um target que falha não apaga a entrega dos outros. Se um target falhar, o comando termina com erro depois que os outros terminam.

Exit code 0 em sucesso, 1 em erro.

Relatório JSON de sucesso:

```json
{
  "status": "ok",
  "duration_ms": 42150,
  "artifacts": [
    {
      "target": "linux",
      "path": "/home/zens/projetos/meu-app/dist/ci/linux/app.AppImage",
      "sha256": "...",
      "size": 123456,
      "signed": true,
      "timestamp": 1798666626
    }
  ],
  "logs_tail": ""
}
```

Em erro, `status` é `"error"`, `artifacts` vem vazio, `error` traz a causa e `logs_tail` traz as últimas 80 linhas do log (sem sucesso, `logs_tail` também aparece, como string vazia). Antes do corte final, o log mantém até 40 linhas anteriores que contenham `error:`, `error[`, `failed`, `panicked` ou `fatal:`.

Quando um target falha, os targets já entregues continuam no `manifest.json`, porque o manifesto é gravado após cada entrega.

### `kiln init`

```
kiln init [--repo <dir>] [--force]
```

Detecta o layout do repositório e escreve `kiln.toml`. Sem `--force`, não sobrescreve um arquivo existente.

- Rust (`Cargo.toml`): alvo `linux` com `cargo build --release` e alvo `windows` com `cargo xwin build --release --target x86_64-pc-windows-msvc`. Os artefatos usam o nome do binário (`package.name`, `[[bin]]` ou `src/main.rs`): `target/release/<nome>` e `target/x86_64-pc-windows-msvc/release/<nome>.exe`. Sem nome de binário, usa `target/release/*`.
- Node (`package.json`): escolhe o gerenciador pelo lockfile (`bun.lock`/`bun.lockb` → bun, `pnpm-lock.yaml` → pnpm, `yarn.lock` → yarn, senão npm) e usa `dist/*` como artefato.
- Workflow (`.github/workflows/*.yml` ou `.yaml`): define `workflow` no alvo `linux` e mantém os artefatos detectados.

O `render_toml` do `init` não escreve a seção `[targets.<nome>.vm]`; targets `qemu-ssh` devem ser adicionados à mão.

### `kiln images build`

```
kiln images build [--target linux|windows|all]
```

Constrói as imagens locais a partir dos Containerfiles embutidos:

- `localhost/kiln-linux:slim` (`Containerfiles/linux.Containerfile`)
- `localhost/kiln-win-cross:slim` (`Containerfiles/win-cross.Containerfile`)

O contexto de build fica num diretório temporário em `/tmp`, para o Podman não usar overlay sobre o sistema de arquivos do projeto.

### `kiln doctor`

```
kiln doctor [--json]
```

Verifica: `podman --version`, existência e conexão do socket (`$XDG_RUNTIME_DIR/podman/podman.sock`, ou `/run/user/<uid>/podman/podman.sock`) e `podman info` com `Rootless=true` (itens obrigatórios). Itens opcionais: `act`, `minisign`, `/dev/kvm` e a presença das imagens locais `localhost/kiln-linux:slim` e `localhost/kiln-win-cross:slim`. Exit code 1 se algum item obrigatório falhar.

### `kiln verify`

```
kiln verify [--repo <dir>] [--target <nome>]... [--pubkey <chave.pub>] [--json]
```

Confere, em cada `<output_dir>/<target>/`:

- se todos os arquivos listados em `SHA256SUMS.txt` existem e têm o hash certo;
- se todo arquivo do diretório está listado em `SHA256SUMS.txt`;
- se cada `.minisig` presente passa no `minisign -V` com a chave pública.

A chave pública vem de `--pubkey`, de `KILN_MINISIGN_PUBKEY` ou de `~/.minisign/minisign.pub`. Se houver assinatura e nenhuma chave pública, isso é um problema. Artefatos sem `.minisig` são contados como não assinados e não falham. Exit code 1 se houver qualquer problema.

### `kiln clean`

```
kiln clean [--repo <dir>] [--output] [--caches] [--images] [--all]
```

Remove o que o kiln criou:

- `--output` (padrão quando nenhuma opção é dada): apaga `<output_dir>` (artefatos, manifesto, log) e sobras de `/tmp/kiln-out` e `/tmp/kiln-build-*`.
- `--caches`: remove os volumes Podman `kiln-cargo-registry`, `kiln-bun-cache` e `kiln-xwin-cache`.
- `--images`: remove as imagens locais `localhost/kiln-linux:slim` e `localhost/kiln-win-cross:slim`.
- `--all`: liga as três opções acima.

Itens ausentes são ignorados. Exit code 1 se alguma remoção falhar.

### `kiln mcp`

```
kiln mcp
```

Sobe o servidor MCP over stdio, com as tools:

- `kiln_init(repo_path, force?)` — escreve `kiln.toml` a partir do layout do repo e devolve o caminho e o TOML.
- `kiln_run(repo_path, targets, sign?, workflow?)` — roda o pipeline e devolve o mesmo JSON do `kiln run --json`.
- `kiln_list_artifacts(repo_path)` — lê o `manifest.json` e devolve os artefatos entregues; sem manifesto, varre o `output_dir`.
- `kiln_logs(repo_path, tail_lines?)` — devolve o fim do `<output_dir>/last-run.log` (padrão: 200 linhas).
- `kiln_verify(repo_path, targets?, pubkey?)` — devolve o mesmo JSON do `kiln verify --json`.
- `kiln_doctor()` — devolve o relatório do doctor.

Config de exemplo no cliente MCP:

```json
{
  "mcpServers": {
    "kiln": { "command": "/caminho/para/kiln", "args": ["mcp"] }
  }
}
```

## kiln.toml

Arquivo na raiz do repositório alvo.

```toml
[project]
name = "meu-app"
output_dir = "dist/ci"       # padrão: dist/ci

[env]
secrets_file = ".secrets"    # opcional, relativo ao repo; formato KEY=VALUE por linha

[targets.linux]
engine = "podman"
image = "localhost/kiln-linux:slim"
cmd = "bun run build && cargo build --release"
# workflow = ".github/workflows/build.yml"   # usa act; também usado quando não há cmd
artifacts = ["target/release/*.AppImage", "target/release/*.deb"]
sign_minisign = true
timeout_secs = 3600          # padrão: 3600
env = { NODE_ENV = "production" }

[targets.windows]
engine = "podman-cross"
image = "localhost/kiln-win-cross:slim"
cmd = "cargo xwin build --release --target x86_64-pc-windows-msvc"
artifacts = ["target/x86_64-pc-windows-msvc/release/*.exe"]

[targets.win-vm]
engine = "qemu-ssh"
cmd = "cargo build --release --target x86_64-pc-windows-msvc"
artifacts = ["target/x86_64-pc-windows-msvc/release/*.exe"]
timeout_secs = 1800

[targets.win-vm.vm]
start_cmd = "virsh start win11"
stop_cmd = "virsh shutdown win11"
host = "192.168.122.10"
user = "kiln"                # padrão: kiln
port = 22                    # padrão: 22
key = "~/.ssh/kiln_win11"    # obrigatório
remote_dir = "C:/kiln/work"  # padrão: C:/kiln/work
ready_timeout_secs = 180     # padrão: 180
```

Campos de `[targets.<nome>]`:

| Campo | Tipo | Descrição |
| --- | --- | --- |
| `engine` | string | `podman` (padrão), `podman-cross` ou `qemu-ssh`. |
| `image` | string | Imagem usada pelo Podman. Ignorada pelo `qemu-ssh`. |
| `cmd` | string | Comando rodado no container (ou na VM, no `qemu-ssh`). |
| `workflow` | string | Workflow do act. Usado quando `--workflow` é passado ou quando não há `cmd`. |
| `artifacts` | lista | Globs relativos ao repo. Obrigatório pelo menos um match. |
| `sign_minisign` | bool | Assina todo artefato entregue (padrão: `false`). |
| `timeout_secs` | número | Timeout do comando. |
| `env` | tabela | Variáveis exportadas no job. |
| `vm` | tabela | Configuração do engine `qemu-ssh` (veja abaixo). |

Secrets: o arquivo apontado por `secrets_file` aceita linhas `KEY=VALUE`, comentários com `#` e prefixo `export`. Os valores viram variáveis de ambiente no job e não aparecem na linha de comando do `podman` (só o nome da variável aparece).

### Engines

- **`podman` / `podman-cross`**: `podman run --rm --name kiln-<target>-<ts>` com o repo montado em `/workspace` (`:Z`), `-w /workspace`, e os volumes de cache `kiln-cargo-registry` (`/root/.cargo/registry`), `kiln-bun-cache` (`/root/.bun/install/cache`) e `kiln-xwin-cache` (`/root/.cache/cargo-xwin`). No timeout, o cliente é morto e o container é removido com `podman rm -f`.
- **`act`** (target com `workflow`): `act -W <workflow> --bind --container-architecture linux/amd64` com `DOCKER_HOST` apontando para o socket do Podman e `--secret-file` quando há secrets. `--bind` é necessário para os artefatos do workflow chegarem ao repo no host.
- **`qemu-ssh`**: opcional, para rodar na VM Windows nativa. Executa `start_cmd` (shell do host), espera o SSH responder, envia o repo por tar (exclui `.git` e o `output_dir`), exporta `env` e secrets, roda `cmd` com `bash -lc`, puxa os artefatos que batem com `artifacts` e executa `stop_cmd` se a VM foi ligada pelo `start_cmd`. A VM precisa aceitar comandos bash no shell remoto (OpenSSH do Windows com Git Bash ou WSL).

## Artefatos e entrega

1. Depois que o alvo termina com sucesso, os arquivos que batem com `artifacts` são copiados para um diretório de staging em `/tmp/kiln-out/<ts>-<target>/`. Arquivos dentro do `output_dir` são ignorados, para não recoletar saída de execuções anteriores.
2. Se a assinatura estiver ativa, cada arquivo é assinado no staging com `minisign -Sm <arquivo> -s <chave> -x <arquivo>.minisig`.
3. Os arquivos (e as assinaturas `.minisig`) são copiados para `<repo>/<output_dir>/<target>/`. Nomes repetidos dentro do mesmo target recebem o caminho relativo como prefixo.
4. `<output_dir>/<target>/SHA256SUMS.txt` é gerado com o hash de todos os arquivos do diretório.
5. `<output_dir>/manifest.json` é mesclado: as entradas dos targets que rodaram nesta chamada são substituídas; as dos outros targets ficam.
6. O staging em `/tmp/kiln-out` é apagado.

## Variáveis de ambiente

- `KILN_MINISIGN_KEY`: caminho da chave secreta minisign. Obrigatória quando a assinatura está ativa.
- `KILN_MINISIGN_PASSWORD`: senha da chave, quando ela é criptografada. Vai para o `minisign` pela entrada padrão.
- `KILN_MINISIGN_PUBKEY`: chave pública minisign para o `kiln verify` (também aceita `--pubkey`).
- `XDG_RUNTIME_DIR`: base do caminho do socket do Podman (o padrão é `/run/user/<uid>`).

## Estrutura do projeto

```
kiln/
├── Cargo.toml
├── LICENSE
├── README.md
├── Containerfiles/
│   ├── linux.Containerfile       # debian:bookworm-slim + git, curl, bash, jq, build-essential, pkg-config, minisign
│   └── win-cross.Containerfile   # + mingw-w64, llvm, clang, lld, wine, wine64, wine32, rustup, cargo-xwin
├── src/
│   ├── main.rs                   # entrypoint
│   ├── cli.rs                    # subcomandos, pipeline, doctor, build de imagens
│   ├── mcp.rs                    # servidor MCP (kiln_init, kiln_run, kiln_list_artifacts, kiln_logs, kiln_verify, kiln_doctor)
│   ├── config.rs                 # kiln.toml, autodetecção, secrets
│   ├── artifacts.rs              # coleta por glob, SHA-256, SHA256SUMS.txt, manifest.json
│   ├── sign.rs                   # minisign
│   ├── verify.rs                 # verificação de SHA256SUMS.txt e assinaturas
│   └── runner/
│       ├── mod.rs                # trait Runner, exec com log ao vivo e timeout, trim de logs
│       ├── podman.rs             # engine podman/podman-cross
│       ├── act.rs                # act com --bind sobre o socket do Podman
│       └── qemu_ssh.rs           # engine qemu-ssh
├── tests/
│   └── cli.rs                    # testes de integração do binário
├── ci/
│   └── windows-vm-test.sh        # teste do qemu-ssh contra o OpenSSH do Windows
├── packaging/
│   └── PKGBUILD                  # pacote kiln-bin (binário musl do release)
└── .github/workflows/
    ├── ci.yml                    # clippy, testes, build musl e qemu-ssh via Docker
    ├── release.yml               # tag v* → binário musl + sha256 no GitHub Release
    └── windows-vm.yml            # manual: qemu-ssh contra Windows OpenSSH (WSL + Git Bash)
```

## Testes e CI

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

O workflow `ci` roda clippy, os testes (`src/*` e `tests/cli.rs`), o build estático musl e um job `qemu-ssh`. O job cria um `sshd` Debian em Docker parado; o `kiln run` sobe o contêiner com `vm.start_cmd`, roda, e para o contêiner com `vm.stop_cmd`. Depois do run, o job confere que o contêiner está parado e roda `kiln verify`.

O workflow `windows-vm` (`workflow_dispatch`) usa um runner `windows-latest`: habilita o OpenSSH do Windows com Git Bash como shell padrão, gera uma chave, e roda o kiln (via WSL) com o engine `qemu-ssh` contra o próprio host Windows. Ele exercita o caminho real do shell remoto Windows e já passou no runner do GitHub Actions.

## Distribuição

```bash
cargo install --path .                                   # instala do checkout
./target/release/kiln --version
```

- **Release**: uma tag `v*` dispara o workflow `release`, que compila `x86_64-unknown-linux-musl` e publica `kiln-x86_64-linux-musl` e `.sha256` no GitHub Release.
- **Arch Linux**: `packaging/PKGBUILD` empacota o binário musl do release como `kiln-bin` (`makepkg -si`). `pkgver` precisa ser igual à tag do release (`v<pkgver>`).

## Limites conhecidos

- O engine `qemu-ssh` foi validado de ponta a ponta com um `sshd` real num contêiner Docker (start, espera, envio, execução, coleta e stop) e o mesmo teste roda no CI. O shell remoto precisa aceitar bash. O workflow `windows-vm` cobre o OpenSSH do Windows com Git Bash e já passou no runner do GitHub Actions. Uma VM Windows nativa com `virsh start`/`virsh shutdown` ainda não foi testada pelo projeto; o ciclo de `start_cmd`/`stop_cmd` é coberto pelo contêiner Docker no CI.
- A imagem Windows inclui `wine`, `wine64` e `wine32` para rodar binários de 32 e 64 bits em testes. A compilação cross usa mingw-w64 e `cargo-xwin` com os alvos `x86_64-pc-windows-msvc` e `i686-pc-windows-msvc`. Para 32 bits, use `--xwin-arch x86` (o padrão do cargo-xwin é `x86_64 aarch64`):

```bash
cargo xwin build --release --target i686-pc-windows-msvc --xwin-arch x86
```
- Alvos ARM64 Linux não estão incluídos.

## Licença

MIT. Veja [LICENSE](LICENSE).
