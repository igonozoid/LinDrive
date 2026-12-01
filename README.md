# LinDrive

Cliente de código aberto do Google Drive para desktop, escrito em Rust. Monta o Drive como uma
pasta em que **qualquer aplicativo abre e salva arquivos diretamente**, em **modo streaming**
(só baixa o que é lido), com pastas **disponíveis offline**.

Foco no Linux; o núcleo é independente de plataforma para chegar depois ao Windows e ao macOS.

> **Estado:** em desenvolvimento, ainda não pronto para uso diário.

## Por que

As opções atuais no Linux obrigam a copiar o arquivo para uma pasta local antes de abrir, ou
corrompem arquivos ao salvar a partir de editores (ex.: Inkscape). O LinDrive trata o modo como
os aplicativos realmente salvam (arquivo temporário + `rename`, `O_TRUNC`, escrita no meio do
arquivo) e verifica cada envio por MD5. Veja [`docs/arquitetura.md`](docs/arquitetura.md).

## Como funciona

- Comunicação **somente** pela API pública do Google Drive v3.
- Cada usuário usa as **próprias credenciais OAuth** (Client ID do Google Cloud Console).
- Metadados em SQLite local; conteúdo em cache local com limite de tamanho.
- Documentos Google aparecem como arquivos `.gdoc`/`.gsheet`/`.gslides` que abrem no navegador.

A análise de comportamento do Google Drive para desktop que orientou o projeto está em
[`docs/analise-comportamento.md`](docs/analise-comportamento.md).

## Compilar e testar

Requer Rust (stable) e, para montar, FUSE 3 (`fusermount3`). Não requer bibliotecas C de
desenvolvimento.

```bash
cargo build --release
cargo test
```

## Licença

[MIT](LICENSE).
