# Criar as suas credenciais OAuth do Google

O LinDrive não embute credenciais: cada pessoa usa um projeto próprio no Google Cloud. Isso é
gratuito e evita depender da verificação de um app compartilhado.

> Os nomes abaixo são os do Google Cloud Console em dezembro de 2026 (em português). O Google
> muda os menus com frequência; se algum item tiver outro nome, procure o equivalente.

1. Acesse <https://console.cloud.google.com/> e crie um projeto (ex.: `LinDrive`).
2. Ative a **Google Drive API** para o projeto:
   <https://console.cloud.google.com/apis/library/drive.googleapis.com> → **Ativar**
   (confira se o projeto certo está selecionado no topo da página).
3. Abra o **Google Auth Platform** (<https://console.cloud.google.com/auth/overview>) e conclua a
   configuração inicial (nome do app, e-mail de suporte, público **Externo**).
4. Em **Público-alvo → Usuários de teste**, adicione o seu e-mail do Google.
5. Em **Clientes → Criar cliente** (ou o botão **Criar um cliente OAuth** da Visão geral):
   - **Tipo de aplicativo:** **App para computador**.
   - Dê um nome e clique em **Criar**.
   - Na janela seguinte, clique em **Baixar JSON**. Guarde o arquivo: pode não ser possível ver o
     secret completo depois.
6. No terminal:

   ```bash
   lindrive login --credentials-file ~/Downloads/client_secret_XXXX.apps.googleusercontent.com.json
   ```

   O navegador abre para você autorizar o acesso ao seu Drive. O Google avisa que o app não foi
   verificado: é o seu próprio projeto, então clique em **Avançado → Acessar LinDrive (não
   seguro)** e autorize.

   Depois do login, o JSON baixado não é mais necessário (o LinDrive guarda o que precisa).

## Observações

- O LinDrive pede o escopo `https://www.googleapis.com/auth/drive` (acesso completo aos arquivos
  do Drive), necessário para sincronizar tudo.
- Enquanto o app do seu projeto estiver no status **Em teste**, o Google pode exigir um novo login
  periodicamente (os tokens de projetos em teste expiram). Se isso acontecer, rode
  `lindrive login` de novo, ou publique o app do seu projeto (**Público-alvo → Publicar app**),
  que segue sem verificação para uso próprio.
- O Client secret fica em `~/.config/lindrive/config.toml` e o token de acesso em
  `~/.config/lindrive/refresh_token`, ambos legíveis só pelo seu usuário (permissão 0600).
  Nunca coloque esses arquivos, nem o JSON baixado, em repositórios.
