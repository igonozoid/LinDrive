# Análise de comportamento do Google Drive para desktop

Objetivo: entender **como** o Drive para desktop se comporta, para que o LinDrive ofereça a mesma
experiência no Linux. Nenhum código, chave ou endpoint privado do Google é usado no LinDrive: a
comunicação com o Google é feita **somente pela API pública do Google Drive v3**.

## Material analisado

| Arquivo | Origem | Observação |
|---|---|---|
| `GoogleDriveSetup.exe` (280 MB) | instalador Windows fornecido pelo usuário | recursos `RCDATA` são ZIPs; o `101` contém o app (619 arquivos) |
| `GoogleDrive.dmg` (139 MB) | instalador macOS fornecido pelo usuário | o `7z` lista os `.pkg`, mas extrai `Bom`/`Payload` vazios ou zerados; o REA informa que extração de DMG não é suportada no Linux. **Não analisado.** |

Os instaladores e as extrações ficam em `analise/` e **não são versionados** (`.gitignore`).

## Ferramentas

- [REA](https://github.com/morluto/rea) 7.0.0 (`rea analyze`, `rea analyze-javascript-application`).
- Ghidra 12.2 + JDK 25 como provedor nativo do REA.
- `7z` e `strings` para inventário.

### Limitações desta análise

- `rea analyze GoogleDriveFS.exe` (104 MB) **não terminou** dentro do prazo padrão de 330 s do Ghidra;
  foi relançado com prazo maior e checkpoint. Os resultados abaixo **não dependem** dele.
- `rea analyze-javascript-application` na pasta `html/` processou 8 de 76 fontes antes de ser
  cancelado (os bundles de interface são enormes e repetidos por idioma). Sem conclusões dele.
- As conclusões abaixo vêm de: lista de arquivos do pacote, nomes de módulos e mensagens embutidas
  no executável (`strings`). Elas indicam **o que existe**, não exatamente **como** é implementado.

## Observações (com evidência)

### 1. Drive virtual no Windows usa Dokan

- Evidência: arquivo `dokancc32452.dll` no pacote; símbolos `FileSystem@dokan@@`, módulos
  `apps/drive/fs/dokan/*.cc`; mensagem `FSCTL_VOLUME_LABEL Ioctl received by Dokan Driver.`
- Nenhuma ocorrência de `CfRegisterSyncRoot`/`CfCreatePlaceholders` (Cloud Files API).
- **Conclusão para o LinDrive:** o modelo do Google é um *sistema de arquivos em espaço de usuário*
  (equivalente ao FUSE). No Linux, FUSE é o caminho natural. No Windows, o equivalente seria
  Dokan/WinFsp (decisão adiada: "Linux primeiro").

### 2. Dois modos: *stream* e *mirror*

- Evidência: módulos `apps/drive/fs/core/stream/*` e `apps/drive/fs/core/mirror/{local,cloud,merger}`;
  textos `confirm_switch_to_streaming_my_drive`, `Mirror finished downloading content.`
- **Conclusão:** o usuário escolheu o modo stream com pastas "disponíveis offline" (modo mirror fora
  do escopo inicial).

### 3. Cache de conteúdo com limite, despejo e itens fixados

- Evidência: `apps/drive/cello/content_cache/*`, `content_cache_capacity_heuristic.cc`,
  `CacheSizeLimitPreference`, `CacheEvictionType`, `ttl_eviction_task.cc`, `ALLOW_EVICT`,
  `pinning_wrapper.cc`, `PinnedContent`.
- **Conclusão:** arquivos abertos são baixados para um cache local; o cache tem tamanho máximo e
  despeja os menos usados; itens **fixados** (offline) não são despejados.

### 4. Banco de metadados local separado do conteúdo

- Evidência: `apps/drive/cello/local_store/*`, `cloud_store/*`, `entry_cache.cc`,
  `prefetched_id_store.cc`, `changes_collator.h`, `change_replayer.cc`.
- **Conclusão:** a árvore de arquivos é servida de um banco local (listar pastas não depende da
  rede) e atualizada por um fluxo de mudanças vindo da nuvem.

### 5. Upload a partir do cache, retomável, com área temporária

- Evidência: `CONTENT_CACHE_OPEN_FAILED_FOR_UPLOAD`, `EXTERNAL_CONTENT_CACHE_RESUMABLE_UPLOAD_BYTES_SAVED`,
  `temp_upload_dir=`.
- **Conclusão:** gravações vão primeiro para o disco local e são enviadas depois, com upload
  retomável.

### 6. "Perdidos e achados" em vez de perder dados

- Evidência: `lost_and_found_manager.cc`, `OPERATION_FAILED_AND_FILE_COPIED_TO_LOST_AND_FOUND`,
  `moved_to_lost_and_found_errors_label`.
- **Conclusão:** quando um envio falha de forma definitiva, o conteúdo local é preservado numa pasta
  de recuperação, nunca descartado.

### 7. Documentos Google como arquivos-atalho

- Evidência: extensões `.gdoc`, `.gsheet`, `.gslides` embutidas; tipos
  `application/vnd.google-apps.{document,spreadsheet,presentation,drawing,form,...}`;
  `shortcut_utils.cc`, `shortcut_manager.cc`.
- **Conclusão:** Docs/Planilhas/Apresentações aparecem como pequenos arquivos que abrem no navegador
  (decisão do usuário: igual).

### 8. Atalhos do Drive, drives compartilhados, lixeira

- Evidência: `application/vnd.google-apps.shortcut`, `shortcut_targets_by_id_folder.cc`,
  `application/vnd.google-apps.drive`, `create_shared_drive_dialog.html`, `trash_folder.cc`.

### 9. O cliente oficial usa API interna (não usaremos)

- Evidência: caminhos `/v1/changes:getLargestChangeId`, `/v1/changes:getRemainingCount`.
- Esses endpoints **não** fazem parte da API pública. O LinDrive usa apenas `drive/v3` documentada
  (`changes.getStartPageToken`, `changes.list`, `files.*`, `drives.list`).

## Problemas relatados pelo usuário com soluções atuais no Linux

- Nenhuma solução testada permitiu **abrir o arquivo direto** pelo aplicativo sem copiar antes.
- O rclone **corrompeu arquivos** ao salvar a partir de editores gráficos (Inkscape e
  [TraceDraw](https://github.com/tracedraw/tracedraw)).

### Como o TraceDraw salva (lido no código-fonte, `apps/tracedraw/src/files.rs`, `replace_with`)

1. Grava o desenho inteiro em `<arquivo>.part` e chama `sync_all`.
2. Se o arquivo já existe: reabre o original com `O_TRUNC` e copia o `.part` por cima
   (`std::io::copy`), com `sync_all`; depois apaga o `.part`.
3. Se o arquivo é novo: renomeia o `.part` para o nome final.

Os testes `tracedraw_style_save*` reproduzem essa sequência.

A causa exata no rclone não foi investigada aqui. O LinDrive trata o risco com testes que reproduzem
os padrões de gravação desses aplicativos (ver `docs/arquitetura.md`, seção "Integridade").
