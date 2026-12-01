# Arquitetura do LinDrive

## Objetivos

1. Montar o Google Drive como uma pasta (ex.: `~/LinDrive`) em que **qualquer aplicativo abre e salva
   arquivos diretamente**, sem cópia manual.
2. **Modo streaming**: só baixa o que é lido; listar pastas não usa a rede.
3. **Disponível offline**: o usuário fixa arquivos/pastas; eles ficam sempre no disco.
4. **Nunca corromper nem perder dados.**
5. Linux primeiro; núcleo portável para Windows e macOS.

Fora do escopo inicial: modo espelho (mirror), criptografia do lado do cliente, Google Fotos.

## Visão geral

```
            aplicativos (Inkscape, LibreOffice, ...)
                          │  chamadas POSIX
                    ┌─────▼─────┐
                    │  FUSE      │  lindrive-fuse  (só Linux; Win/Mac terão adaptadores próprios)
                    └─────┬─────┘
                          │  trait Vfs (independente de plataforma)
┌─────────────────────────▼───────────────────────────────┐
│ lindrive-core                                            │
│  ├─ MetadataStore (SQLite): árvore, estados, fila        │
│  ├─ ContentCache: arquivos esparsos + mapa de faixas     │
│  ├─ Vfs: lookup, read, write, rename, ... (regras)       │
│  └─ SyncEngine: mudanças remotas, uploads, offline,      │
│                 conflitos, perdidos e achados, despejo   │
└─────────────────────────┬───────────────────────────────┘
                          │  trait RemoteDrive
                ┌─────────▼─────────┐
                │ lindrive-gdrive    │  API pública Drive v3 + OAuth (Client ID do usuário)
                └───────────────────┘
lindrive (binário): daemon, CLI, ícone de bandeja; lindrive-gui: janela de configurações
```

O `RemoteDrive` é um trait: os testes usam uma implementação em memória (`FakeDrive`), sem rede.

## Modelo de dados

Cada item tem um `ino` local estável (inteiro) e, quando já existe na nuvem, um `remote_id`.

| Campo | Uso |
|---|---|
| `ino`, `parent_ino`, `name` | árvore exibida |
| `remote_id`, `kind` (pasta, arquivo, doc Google, atalho) | identidade na nuvem |
| `size`, `mtime`, `md5`, `head_revision` | versão remota conhecida |
| `local_state` | `clean`, `dirty` (alterado localmente), `local_only` (ainda não enviado) |
| `pinned` | disponível offline |
| `cached_ranges` | faixas do conteúdo já presentes no cache |

### Nomes

- No Drive, uma pasta pode ter **dois itens com o mesmo nome**; no Linux não. O segundo recebe um
  sufixo estável com parte do ID: `relatorio (1a2b3c).pdf`.
- `/` é permitido em nomes do Drive e proibido no Linux: exibido como `∕` (U+2215) e convertido de
  volta ao enviar.

### Árvore exibida

```
~/LinDrive/
├── Meu Drive/
├── Drives compartilhados/<nome do drive>/
└── Compartilhados comigo/          (somente leitura de estrutura)
```

Documentos Google viram `Nome.gdoc`, `Nome.gsheet`, `Nome.gslides` etc.: arquivos JSON pequenos
com a URL; o LinDrive registra o tipo MIME e um manipulador (`lindrive open`) que abre o navegador.
Atalhos do Drive aparecem como o item de destino.

## Leitura em streaming

1. `open` só leitura não baixa nada.
2. `read(offset, len)`: se a faixa não está no cache, baixa com `Range: bytes=` alinhado a blocos
   (padrão 1 MiB), com leitura antecipada em leituras sequenciais.
3. O conteúdo fica num arquivo esparso por item, identificado pela revisão; se a revisão remota
   muda, o cache antigo é descartado (a menos que haja alteração local — ver Conflitos).
4. Ao completar o download, o MD5 é conferido com o `md5Checksum` do Drive.

## Escrita (o ponto onde outros falham)

Princípio: **a fonte da verdade durante a edição é o arquivo local completo**. Nunca se envia um
arquivo parcialmente baixado ou ainda aberto para escrita.

1. `open` com escrita sem `O_TRUNC`: baixa o arquivo **inteiro** antes de devolver o descritor
   (como o Drive oficial). Com `O_TRUNC` ou arquivo novo: nada a baixar.
2. `write`, `truncate`, `fallocate`: aplicados ao arquivo do cache; item vira `dirty`.
3. `fsync`: grava no disco local (durabilidade local); não força upload.
4. Upload é agendado quando **não há mais descritores de escrita abertos**, após um intervalo de
   estabilização (padrão 3 s) sem novas mudanças.
5. Antes de enviar, o conteúdo é **copiado para uma área de envio** (snapshot) e o MD5 calculado.
   Novas gravações durante o envio não afetam o que está sendo enviado.
6. Após o envio, o MD5 devolvido pelo Drive é comparado com o do snapshot. Divergência = erro,
   nova tentativa; o item continua `dirty`.

### Salvamento atômico (escreve temporário + `rename` por cima)

Inkscape (GIO), LibreOffice e muitos editores salvam assim. Tratamento:

- O temporário é `local_only`; se for apagado ou renomeado antes do upload, **nunca vai para a rede**.
- `rename(temp, alvo)` com `alvo` já existente na nuvem: o conteúdo do temporário passa a ser
  **nova revisão do mesmo arquivo** (mesmo ID, compartilhamentos e histórico preservados), e o
  temporário desaparece.

### Conflitos

Antes de enviar, compara-se a revisão-base (de quando a edição começou) com a revisão atual na
nuvem. Se a nuvem mudou, a versão local é enviada como **cópia de conflito**
(`nome (conflito LinDrive AAAA-MM-DD HHMM).ext`) e a da nuvem é mantida no nome original.
Nenhuma das duas se perde.

### Perdidos e achados

Se um envio falha de forma definitiva (ex.: sem permissão), o conteúdo é movido para
`~/.local/share/lindrive/<conta>/perdidos-e-achados/` e o usuário é avisado.

## Sincronização com a nuvem

- `changes.getStartPageToken` + `changes.list` (com `includeItemsFromAllDrives`,
  `supportsAllDrives`) em intervalos (padrão 15 s) e ao acordar/reconectar.
- Mudanças aplicadas no banco; itens com alteração local nunca são sobrescritos (vão para Conflitos).
- Fila de operações locais (criar, renomear, mover, apagar → lixeira do Drive, enviar) persistida no
  SQLite, processada em ordem por item, com repetição exponencial em falhas de rede.

## Disponível offline e despejo

- Fixar uma pasta fixa tudo dentro dela, inclusive o que for criado depois.
- Um trabalhador baixa em segundo plano tudo o que está fixado.
- O cache tem limite (padrão 10 GiB). Despejo por menos usado recentemente, **exceto** itens
  fixados, abertos, `dirty` ou `local_only`.
- Fixar pelo ícone de bandeja/janela, pela CLI (`lindrive pin <caminho>`) ou por atributo estendido
  (`setfattr -n user.lindrive.pinned -v 1 <arquivo>`), o que permite scripts do gerenciador de
  arquivos.

## Autenticação

- OAuth 2.0 para apps instalados, redirecionamento para `127.0.0.1` (porta aleatória) com PKCE.
- Cada usuário informa o **próprio** Client ID/Secret (tipo "Desktop app", criado no Google Cloud
  Console). Escopo: `https://www.googleapis.com/auth/drive`.
- O refresh token fica em `~/.config/lindrive/refresh_token` com permissão 0600 (como o rclone).
  Guardar no chaveiro do sistema (Secret Service) é uma melhoria planejada.

## Diretórios

| Uso | Linux |
|---|---|
| Configuração | `~/.config/lindrive/config.toml` |
| Banco e cache | `~/.local/share/lindrive/<conta>/` |
| Ponto de montagem | `~/LinDrive` (configurável) |

## Integridade: como provamos que não corrompe

Testes automatizados montam o FUSE de verdade (sobre o `FakeDrive`) e reproduzem padrões de
aplicativos: temporário + `rename` por cima, `O_TRUNC` + regravação, escrita no meio do arquivo,
`append`, `fsync`, leitura durante o envio, arquivos grandes, nomes duplicados. Cada teste compara
o conteúdo final enviado, byte a byte, com o esperado.

## Crates

| Crate | Responsabilidade | Plataformas |
|---|---|---|
| `lindrive-core` | modelo, SQLite, cache, regras do VFS, motor de sincronização, `FakeDrive` | todas |
| `lindrive-gdrive` | cliente Drive v3, OAuth | todas |
| `lindrive-fuse` | adaptador FUSE | Linux (macOS futuro) |
| `lindrive` | daemon, CLI, bandeja | todas |
| `lindrive-gui` | janela de configurações (egui) | todas |

Dependências escolhidas para **não exigir bibliotecas C de desenvolvimento**: `fuser` sem `libfuse`
(usa `fusermount3`), `rusqlite` com SQLite embutido, `ureq` com `rustls`.
