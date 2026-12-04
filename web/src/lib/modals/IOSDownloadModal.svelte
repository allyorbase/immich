<script lang="ts">
  import { canPreviewDownload, canShareFiles } from '$lib/utils/ios-download';
  import { Button, Modal, ModalBody, ModalFooter } from '@immich/ui';
  import { mdiDownload } from '@mdi/js';
  import { onMount } from 'svelte';
  import { t } from 'svelte-i18n';

  type Props = {
    loadFiles: (signal: AbortSignal) => Promise<File[]>;
    onClose: () => void;
  };

  const { loadFiles, onClose }: Props = $props();
  const controller = new AbortController();
  let files = $state<File[]>([]);
  let previews = $state<{ file: File; url: string; failed: boolean }[]>([]);
  let loading = $state(true);
  let sharing = $state(false);
  let error = $state<'download_failed' | 'ios_download_share_failed'>();
  const shareable = $derived(canShareFiles(files));

  const close = () => {
    controller.abort();
    onClose();
  };

  const share = async () => {
    if (sharing || !shareable || controller.signal.aborted) {
      return;
    }

    sharing = true;
    error = undefined;
    try {
      // Keep this directly in the click handler: awaiting anything first can
      // lose the user activation required to open the iOS share sheet.
      await navigator.share({ files: [...files] });
      if (!controller.signal.aborted) {
        close();
      }
    } catch (error_) {
      if (controller.signal.aborted) {
        return;
      }
      if (error_ instanceof DOMException && error_.name === 'AbortError') {
        close();
      } else {
        error = 'ios_download_share_failed';
      }
    } finally {
      sharing = false;
    }
  };

  const prepare = async () => {
    loading = true;
    error = undefined;
    try {
      const downloaded = await loadFiles(controller.signal);
      if (controller.signal.aborted) {
        return;
      }
      files = downloaded;
      previews = files.map((file) => ({ file, url: URL.createObjectURL(file), failed: false }));
      loading = false;

      // A slow download may outlive the initiating tap. In that case the
      // visible button below provides a fresh gesture, without navigating.
      if (canShareFiles(files) && navigator.userActivation?.isActive) {
        await share();
      }
    } catch {
      if (!controller.signal.aborted) {
        error = 'download_failed';
      }
    } finally {
      loading = false;
    }
  };

  onMount(() => {
    void prepare();
    return () => {
      controller.abort();
      for (const { url } of previews) {
        URL.revokeObjectURL(url);
      }
    };
  });
</script>

<Modal title={$t('download')} icon={mdiDownload} onClose={close} size="small">
  <ModalBody>
    <div class="flex flex-col gap-4">
      {#if loading}
        <p role="status">{$t('share_dialog_preparing')}</p>
      {:else}
        {#if error}
          <p role="alert">{$t(error)}</p>
        {/if}

        {#if files.length > 0}
          {#if shareable}
            <p>{$t('ios_download_ready')}</p>
          {:else if !globalThis.isSecureContext}
            <p>{$t('ios_download_https')}</p>
          {/if}

          {#if previews.some(({ file, failed }) => canPreviewDownload(file) && !failed)}
            <p>{$t('ios_download_hold_to_save')}</p>
          {/if}

          {#each previews as preview (preview.url)}
            <div class="flex flex-col gap-2">
              <p class="text-sm wrap-anywhere">{preview.file.name}</p>
              {#if canPreviewDownload(preview.file) && !preview.failed}
                <img
                  src={preview.url}
                  alt={preview.file.name}
                  class="download-preview max-h-[50dvh] w-full object-contain"
                  onerror={() => (preview.failed = true)}
                />
              {:else if !shareable}
                <p>{$t('ios_download_unsupported')}</p>
              {/if}
            </div>
          {/each}
        {/if}
      {/if}
    </div>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full flex-col gap-2">
      {#if !loading && shareable}
        <Button fullWidth onclick={share} disabled={sharing}>{$t('ios_download_save_or_share')}</Button>
      {:else if !loading && error === 'download_failed'}
        <Button fullWidth onclick={prepare}>{$t('ios_download_retry')}</Button>
      {/if}
      <Button fullWidth onclick={close}>{$t('close')}</Button>
    </div>
  </ModalFooter>
</Modal>

<style>
  .download-preview {
    /* Restore the system image menu even when the viewer disables callouts. */
    -webkit-touch-callout: default;
    -webkit-user-select: auto;
    user-select: auto;
  }
</style>
