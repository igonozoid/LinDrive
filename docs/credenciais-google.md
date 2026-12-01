# Criar as suas credenciais OAuth do Google

O LinDrive não embute credenciais: cada pessoa usa um projeto próprio no Google Cloud. Isso é
gratuito e evita depender da verificação de um app compartilhado.

> Os nomes dos menus do Google Cloud Console mudam com frequência. Se algum item abaixo estiver
> com outro nome, procure o equivalente.

1. Acesse <https://console.cloud.google.com/> e crie um projeto (ex.: `lindrive`).
2. Em **APIs e serviços → Biblioteca**, ative a **Google Drive API**.
3. Configure a **tela de consentimento OAuth** (Google Auth Platform):
   - Público: **Externo**.
   - Em **Usuários de teste**, adicione o seu e-mail do Google.
4. Em **Credenciais → Criar credenciais → ID do cliente OAuth**, escolha o tipo
   **App para computador** (Desktop app). Copie o **Client ID** e o **Client secret**.
5. No terminal:

   ```bash
   lindrive login
   ```

   Cole o Client ID e o Client secret quando pedidos. O navegador abre para você autorizar o acesso
   ao seu Drive. O Google mostrará um aviso de que o app não foi verificado: é o seu próprio
   projeto, então pode continuar.

## Observações

- O LinDrive pede o escopo `https://www.googleapis.com/auth/drive` (acesso completo aos arquivos
  do Drive), necessário para sincronizar tudo.
- Enquanto o app do seu projeto estiver no status **Em teste**, o Google pode exigir um novo login
  periodicamente (os tokens de projetos em teste expiram). Se isso acontecer, rode
  `lindrive login` de novo, ou publique o app do seu projeto (status **Em produção**), que segue
  sem verificação para uso próprio.
- O Client secret fica em `~/.config/lindrive/config.toml` e o token de acesso em
  `~/.config/lindrive/refresh_token`, ambos legíveis só pelo seu usuário (permissão 0600).
