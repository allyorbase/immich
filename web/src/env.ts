import { defineEnvVars } from '@sveltejs/kit/env';

export const variables = defineEnvVars({
  PUBLIC_IMMICH_DEV_BYPASS_AUTH: { public: true, static: true },
  PUBLIC_IMMICH_BUY_HOST: { public: true, static: true },
  PUBLIC_IMMICH_PAY_HOST: { public: true, static: true },
});
