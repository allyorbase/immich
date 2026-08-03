<script lang="ts">
  import ClassicChromeBanner from '$lib/components/asset-viewer/ClassicChromeBanner.svelte';
  import DetailPanelDevelopSlider from '$lib/components/asset-viewer/DetailPanelDevelopSlider.svelte';
  import FujifilmFilmSimulationBanner from '$lib/components/asset-viewer/FujifilmFilmSimulationBanner.svelte';
  import { waitForWebsocketEvent } from '$lib/stores/websocket';
  import {
    createFujiDevelopParameters,
    defaultFujiDevelopSettings,
    findFujiDevelopEdit,
    FUJI_DEVELOP_CONTROL_CONFIG,
    FUJI_DEVELOP_READY_TIMEOUT_MS,
    fujiDevelopSignature,
    getAsShotFujiProfileSlug,
    isFujiDevelopParameters,
    isSupportedFujiRawAsset,
    mergeFujiDevelopEdit,
    prepareFujiDevelopPreview,
    renderFujiDevelopPreview,
    type FujiDevelopedAsset,
    type FujiDevelopParameters,
    type FujiDevelopPreview,
    type FujiDevelopSettings,
    type StoredAssetEdit,
  } from '$lib/utils/fuji-develop';
  import {
    FUJI_FILM_SIMULATIONS,
    getFilmSimulationBySlug,
    getFilmSimulationGraphic,
    type FujiFilmSimulationSlug,
  } from '$lib/utils/film-simulation';
  import { filmSimulationBannerConfigs } from '$lib/utils/film-simulation-banner';
  import { handleError } from '$lib/utils/handle-error';
  import { editAsset, getAssetEdits, type AssetEditsCreateDto, type AssetResponseDto } from '@immich/sdk';
  import { toastManager } from '@immich/ui';
  import { onDestroy } from 'svelte';
  import { t } from 'svelte-i18n';

  interface Props {
    filmMode: string;
    asShotFilmMode?: string;
    asset?: AssetResponseDto;
    sourceAsset?: AssetResponseDto;
    isOwner?: boolean;
    developEnabled?: boolean;
    onDeveloped?: (result: FujiDevelopedAsset) => Promise<void> | void;
    onPreviewed?: (result: FujiDevelopPreview) => Promise<void> | void;
    onPreviewCleared?: (sourceAssetId: string) => Promise<void> | void;
  }

  type RenderState = 'idle' | 'rendering' | 'pending' | 'ready' | 'error';
  type PreviewState = 'idle' | 'waiting' | 'rendering' | 'ready' | 'error';

  let {
    filmMode,
    asShotFilmMode,
    asset,
    sourceAsset,
    isOwner = false,
    developEnabled = true,
    onDeveloped,
    onPreviewed,
    onPreviewCleared,
  }: Props = $props();
  let resolvedAsShotFilmMode = $derived(asShotFilmMode ?? filmMode);
  let selectorOpen = $state(false);
  let levelsOpen = $state(false);
  let isLoading = $state(false);
  let activeApply = $state<{ sourceAssetId: string; sequence: number }>();
  let loadError = $state('');
  let applyError = $state('');
  let renderState = $state<RenderState>('idle');
  let previewState = $state<PreviewState>('idle');
  let previewError = $state('');
  let storedEdits = $state<StoredAssetEdit[]>([]);
  let editAssetId = $state<string>();
  let settings = $state<FujiDevelopSettings>(defaultFujiDevelopSettings());
  let profileSlug = $state<FujiFilmSimulationSlug>(getAsShotFujiProfileSlug(asShotFilmMode ?? filmMode));
  let persistedProfileSlug = $state<FujiFilmSimulationSlug>();
  let lastDisplayedPreviewSlug = $state<FujiFilmSimulationSlug>();
  let savedSignature = $state<string>();
  let initialDraftSignature = $state<string>();
  let hasUnpublishedEdit = $state(false);
  let loadSequence = 0;
  let applySequence = 0;
  let previewSequence = 0;
  let previewTimer: ReturnType<typeof setTimeout> | undefined;
  let previewAbort: AbortController | undefined;
  let prepareAbort: AbortController | undefined;
  let displayContextKey: string | undefined;
  let lastDisplayedPreviewSequence = 0;

  let canEdit = $derived(
    Boolean(
      developEnabled &&
      asset &&
      sourceAsset &&
      isOwner &&
      !sourceAsset.isOffline &&
      isSupportedFujiRawAsset(sourceAsset),
    ),
  );
  let isApplying = $derived(Boolean(sourceAsset?.id && activeApply?.sourceAssetId === sourceAsset.id));
  let isPreviewing = $derived(previewState === 'waiting' || previewState === 'rendering');
  let selectedGraphic = $derived(getFilmSimulationBySlug(profileSlug));
  // The banner describes the pixels that are actually visible: a successfully
  // displayed transient preview, then the exact mapped edit JPEG's published
  // recipe, and otherwise the selected asset's own immutable EXIF identity.
  // `profileSlug` is deliberately not used here because it changes before a
  // requested preview has rendered.
  let displayedProfileSlug = $derived(lastDisplayedPreviewSlug ?? persistedProfileSlug);
  let graphic = $derived(
    displayedProfileSlug ? getFilmSimulationBySlug(displayedProfileSlug) : getFilmSimulationGraphic(filmMode),
  );
  let displayTitle = $derived(displayedProfileSlug ? getFilmSimulationBySlug(displayedProfileSlug).label : filmMode);
  let isClassicChrome = $derived(graphic?.slug === 'classic-chrome');
  let bannerConfig = $derived(graphic?.banner ? filmSimulationBannerConfigs[graphic.banner] : undefined);
  let isVectorBanner = $derived(isClassicChrome || Boolean(bannerConfig));
  let draftParameters = $derived(createFujiDevelopParameters(profileSlug, settings));
  let controlsDisabled = $derived(isLoading || isApplying || Boolean(loadError));
  let hasUnsavedChanges = $derived(
    !isLoading &&
      (hasUnpublishedEdit || savedSignature === undefined || savedSignature !== fujiDevelopSignature(draftParameters)),
  );

  const cancelPreviewRequest = () => {
    previewSequence++;
    if (previewTimer) {
      clearTimeout(previewTimer);
      previewTimer = undefined;
    }
    previewAbort?.abort();
    previewAbort = undefined;
  };

  const cancelPreviewPreparation = () => {
    prepareAbort?.abort();
    prepareAbort = undefined;
  };

  const resetDisplayedPreview = (sequenceFloor = previewSequence) => {
    lastDisplayedPreviewSequence = Math.max(lastDisplayedPreviewSequence, sequenceFloor);
    lastDisplayedPreviewSlug = undefined;
  };

  const clearDisplayedPreview = (sourceAssetId: string) => {
    resetDisplayedPreview();
    void onPreviewCleared?.(sourceAssetId);
  };

  const startPreviewPreparation = (sourceAssetId: string) => {
    cancelPreviewPreparation();
    const controller = new AbortController();
    prepareAbort = controller;
    void prepareFujiDevelopPreview({ sourceAssetId, signal: controller.signal })
      // Python/older sidecars may not expose /prepare. This optimization is
      // deliberately best-effort; /preview remains the authoritative path.
      .catch(() => undefined)
      .finally(() => {
        if (prepareAbort === controller) {
          prepareAbort = undefined;
        }
      });
  };

  const toStoredEdits = (edits: Array<{ id?: string; action: unknown; parameters: unknown }>): StoredAssetEdit[] =>
    edits
      .filter(
        (edit): edit is { id?: string; action: string; parameters: Record<string, unknown> } =>
          typeof edit.action === 'string' && Boolean(edit.parameters) && typeof edit.parameters === 'object',
      )
      .map(({ id, action, parameters }) => ({ id, action, parameters }));

  const settingsFromParameters = (parameters: FujiDevelopParameters): FujiDevelopSettings => ({
    exposure: parameters.exposure,
    contrast: parameters.contrast,
    highlights: parameters.highlights,
    shadows: parameters.shadows,
    whites: parameters.whites,
    blacks: parameters.blacks,
    temperature: parameters.temperature,
    tint: parameters.tint,
    vibrance: parameters.vibrance,
    saturation: parameters.saturation,
  });

  const loadEdits = async (
    selectedAsset: AssetResponseDto,
    source: AssetResponseDto,
    asShotSlug: FujiFilmSimulationSlug,
    sequence: number,
  ) => {
    cancelPreviewRequest();
    startPreviewPreparation(source.id);
    isLoading = true;
    loadError = '';
    applyError = '';
    previewError = '';
    previewState = 'idle';
    selectorOpen = false;
    renderState = 'idle';

    try {
      // The server resolves any member of the stack to the durable Fuji edit
      // mapping. This is authoritative even when the edit JPEG is only reserved
      // after a failed first render, and avoids guessing from filenames.
      const response = await getAssetEdits({ id: selectedAsset.id });
      const edits = toStoredEdits(response.edits as Array<{ id?: string; action: unknown; parameters: unknown }>);
      if (sequence !== loadSequence) {
        return;
      }

      const developEdit = findFujiDevelopEdit(edits);
      editAssetId = response.assetId !== selectedAsset.id || Boolean(developEdit) ? response.assetId : undefined;
      storedEdits = edits;
      persistedProfileSlug =
        response.assetId === selectedAsset.id && developEdit ? developEdit.parameters.profileSlug : undefined;
      profileSlug = developEdit?.parameters.profileSlug ?? asShotSlug;
      settings = developEdit ? settingsFromParameters(developEdit.parameters) : defaultFujiDevelopSettings();
      savedSignature = developEdit ? fujiDevelopSignature(developEdit.parameters) : undefined;
      initialDraftSignature = fujiDevelopSignature(createFujiDevelopParameters(profileSlug, settings));
      hasUnpublishedEdit = false;
      renderState = developEdit ? 'ready' : 'idle';
    } catch (error) {
      if (sequence === loadSequence) {
        loadError =
          handleError(error, $t('fuji_develop_load_error'), { notify: false }) ?? $t('fuji_develop_load_error');
        storedEdits = [];
        editAssetId = undefined;
        persistedProfileSlug = undefined;
        profileSlug = asShotSlug;
        settings = defaultFujiDevelopSettings();
        savedSignature = undefined;
        initialDraftSignature = fujiDevelopSignature(createFujiDevelopParameters(profileSlug, settings));
        hasUnpublishedEdit = false;
      }
    } finally {
      if (sequence === loadSequence) {
        isLoading = false;
      }
    }
  };

  $effect(() => {
    const selectedAsset = canEdit ? asset : undefined;
    const source = canEdit ? sourceAsset : undefined;
    const asShotSlug = getAsShotFujiProfileSlug(resolvedAsShotFilmMode);
    const sequence = ++loadSequence;
    const nextDisplayContextKey = selectedAsset && source ? `${selectedAsset.id}:${source.id}` : undefined;

    if (displayContextKey !== nextDisplayContextKey) {
      cancelPreviewRequest();
      displayContextKey = nextDisplayContextKey;
      persistedProfileSlug = undefined;
      resetDisplayedPreview();
    }

    if (!selectedAsset || !source) {
      const resetSettings = defaultFujiDevelopSettings();
      cancelPreviewRequest();
      cancelPreviewPreparation();
      storedEdits = [];
      editAssetId = undefined;
      persistedProfileSlug = undefined;
      profileSlug = asShotSlug;
      settings = resetSettings;
      savedSignature = undefined;
      initialDraftSignature = fujiDevelopSignature(createFujiDevelopParameters(asShotSlug, resetSettings));
      hasUnpublishedEdit = false;
      isLoading = false;
      return;
    }

    void loadEdits(selectedAsset, source, asShotSlug, sequence);
    return () => {
      if (loadSequence === sequence) {
        loadSequence++;
      }
      cancelPreviewRequest();
      cancelPreviewPreparation();
    };
  });

  const clearTransientPreview = () => {
    cancelPreviewRequest();
    previewState = 'idle';
    previewError = '';
    if (sourceAsset) {
      clearDisplayedPreview(sourceAsset.id);
    } else {
      resetDisplayedPreview();
    }
  };

  const renderDraftPreview = async (
    parameters: FujiDevelopParameters,
    mergedEdits: StoredAssetEdit[],
    sourceAssetId: string,
    selectedAssetId: string,
    sequence: number,
  ) => {
    const controller = new AbortController();
    previewAbort = controller;
    previewTimer = undefined;
    previewState = 'rendering';
    previewError = '';

    try {
      const result = await renderFujiDevelopPreview({
        sourceAssetId,
        edits: mergedEdits,
        signal: controller.signal,
      });
      if (sequence !== previewSequence || sourceAsset?.id !== sourceAssetId || asset?.id !== selectedAssetId) {
        return;
      }
      if (onPreviewed) {
        await onPreviewed(result);
        if (
          sourceAsset?.id === sourceAssetId &&
          asset?.id === selectedAssetId &&
          sequence >= lastDisplayedPreviewSequence
        ) {
          lastDisplayedPreviewSequence = sequence;
          lastDisplayedPreviewSlug = parameters.profileSlug;
        }
      }
      if (sequence === previewSequence && sourceAsset?.id === sourceAssetId && asset?.id === selectedAssetId) {
        previewState = 'ready';
      }
    } catch (error) {
      if (sequence !== previewSequence || controller.signal.aborted || (error as Error)?.name === 'AbortError') {
        return;
      }
      clearDisplayedPreview(sourceAssetId);
      previewState = 'error';
      previewError =
        handleError(error, $t('fuji_develop_preview_error'), { notify: false }) ?? $t('fuji_develop_preview_error');
    } finally {
      if (sequence === previewSequence) {
        previewAbort = undefined;
      }
    }
  };

  const queueDraftPreview = (parameters = createFujiDevelopParameters(profileSlug, settings)) => {
    if (!asset || !sourceAsset || !canEdit || isLoading || isApplying || loadError) {
      return;
    }
    if (!isFujiDevelopParameters(parameters)) {
      clearDisplayedPreview(sourceAsset.id);
      previewState = 'error';
      previewError = $t('fuji_develop_invalid_settings');
      return;
    }

    const signature = fujiDevelopSignature(parameters);
    if (signature === initialDraftSignature) {
      clearTransientPreview();
      return;
    }

    cancelPreviewRequest();
    const sequence = ++previewSequence;
    const sourceAssetId = sourceAsset.id;
    const selectedAssetId = asset.id;
    const mergedEdits = mergeFujiDevelopEdit(storedEdits, parameters);
    previewState = 'waiting';
    previewError = '';
    previewTimer = setTimeout(() => {
      void renderDraftPreview(parameters, mergedEdits, sourceAssetId, selectedAssetId, sequence);
    }, 350);
  };

  const saveParameters = async (parameters: FujiDevelopParameters) => {
    if (!asset || !sourceAsset || !canEdit || isApplying || isLoading || loadError) {
      return;
    }

    if (!isFujiDevelopParameters(parameters)) {
      renderState = 'error';
      applyError = $t('fuji_develop_invalid_settings');
      toastManager.danger(applyError);
      return;
    }

    const sourceAssetId = sourceAsset.id;
    cancelPreviewRequest();
    cancelPreviewPreparation();
    previewState = 'idle';
    previewError = '';
    const sequence = ++applySequence;
    const mergedEdits = mergeFujiDevelopEdit(storedEdits, parameters);
    const requestedSignature = fujiDevelopSignature(parameters);
    activeApply = { sourceAssetId, sequence };
    applyError = '';
    renderState = 'rendering';
    const completionWait = new AbortController();

    try {
      const editCompleted = waitForWebsocketEvent(
        'AssetEditReadyV2',
        (event) => {
          if (event.sourceAssetId !== sourceAssetId || (editAssetId && event.asset.id !== editAssetId)) {
            return false;
          }
          const completedEdits = toStoredEdits(
            event.edit as unknown as Array<{ id?: string; action: unknown; parameters: unknown }>,
          );
          const completedDevelopEdit = findFujiDevelopEdit(completedEdits);
          return completedDevelopEdit
            ? fujiDevelopSignature(completedDevelopEdit.parameters) === requestedSignature
            : false;
        },
        FUJI_DEVELOP_READY_TIMEOUT_MS,
        completionWait.signal,
      );
      const editFailed: Promise<never> = waitForWebsocketEvent(
        'AssetEditFailedV1',
        (event) => {
          if (event.sourceAssetId !== sourceAssetId || (editAssetId && event.assetId !== editAssetId)) {
            return false;
          }
          const failedEdits = toStoredEdits(
            event.edit as unknown as Array<{ id?: string; action: unknown; parameters: unknown }>,
          );
          const failedDevelopEdit = findFujiDevelopEdit(failedEdits);
          return failedDevelopEdit ? fujiDevelopSignature(failedDevelopEdit.parameters) === requestedSignature : false;
        },
        FUJI_DEVELOP_READY_TIMEOUT_MS,
        completionWait.signal,
      ).then(() => {
        throw new Error('Fuji RAW derivative rendering failed');
      });

      const completion = Promise.race([editCompleted, editFailed]);
      const editRequest = editAsset({
        // Always authorize through the immutable RAW. After a failed first
        // render the reserved JPEG UUID deliberately has no asset row yet;
        // the server-side RAW mapping still reuses that exact UUID.
        id: sourceAssetId,
        assetEditsCreateDto: { edits: mergedEdits } as unknown as AssetEditsCreateDto,
      }).then((response) => {
        if (activeApply?.sourceAssetId === sourceAssetId && activeApply.sequence === sequence) {
          editAssetId = response.assetId;
          storedEdits = toStoredEdits(response.edits as Array<{ id?: string; action: unknown; parameters: unknown }>);
          hasUnpublishedEdit = true;
        }
        return response;
      });
      const [response, [completedEvent]] = await Promise.all([editRequest, completion]);

      if (completedEvent.asset.id !== response.assetId) {
        throw new Error('Fuji RAW renderer completed an unexpected edit asset');
      }

      const completedEdits = toStoredEdits(
        completedEvent.edit as unknown as Array<{ id?: string; action: unknown; parameters: unknown }>,
      );

      if (sourceAsset?.id === sourceAssetId && activeApply?.sequence === sequence) {
        editAssetId = response.assetId;
        storedEdits = completedEdits;
        savedSignature = requestedSignature;
        initialDraftSignature = requestedSignature;
        hasUnpublishedEdit = false;
        renderState = 'ready';
        toastManager.primary($t('fuji_develop_success'));
      }

      if (onDeveloped) {
        const developed = onDeveloped({ sourceAssetId, editAssetId: response.assetId });
        // AssetViewer clears the transient blob synchronously at the start of
        // this callback. Stop identifying it as the displayed preview while
        // the canonical edit asset and refreshed stack are fetched.
        if (asset?.id === response.assetId) {
          persistedProfileSlug = parameters.profileSlug;
        }
        resetDisplayedPreview();
        await developed;
      }
    } catch (error) {
      if (sourceAsset?.id !== sourceAssetId || activeApply?.sequence !== sequence) {
        return;
      }

      if (error instanceof Error && error.message.startsWith('Timeout waiting for event:')) {
        renderState = 'pending';
        applyError = $t('fuji_develop_pending');
        toastManager.info(applyError);
      } else {
        renderState = 'error';
        applyError = handleError(error, $t('fuji_develop_apply_error')) ?? $t('fuji_develop_apply_error');
      }
    } finally {
      completionWait.abort();
      if (activeApply?.sequence === sequence) {
        activeApply = undefined;
      }
    }
  };

  const applyDevelop = () => saveParameters(draftParameters);

  const selectProfile = (slug: FujiFilmSimulationSlug) => {
    profileSlug = slug;
    selectorOpen = false;
    const parameters = createFujiDevelopParameters(slug, settings);
    queueDraftPreview(parameters);
  };

  const resetDevelop = () => {
    const resetSettings = defaultFujiDevelopSettings();
    const resetProfile = getAsShotFujiProfileSlug(resolvedAsShotFilmMode);
    settings = resetSettings;
    profileSlug = resetProfile;
    selectorOpen = false;
    queueDraftPreview(createFujiDevelopParameters(resetProfile, resetSettings));
  };

  const setNullableSetting = (name: 'temperature' | 'tint', value: string) => {
    const numericValue = Number(value);
    const config = FUJI_DEVELOP_CONTROL_CONFIG[name];
    settings[name] =
      value === '' || !Number.isFinite(numericValue)
        ? null
        : Math.min(config.maximum, Math.max(config.minimum, numericValue));
    queueDraftPreview();
  };

  onDestroy(() => {
    cancelPreviewRequest();
    cancelPreviewPreparation();
    if (sourceAsset) {
      clearDisplayedPreview(sourceAsset.id);
    } else {
      resetDisplayedPreview();
    }
  });
</script>

{#snippet simulationGraphic()}
  {#if isClassicChrome}
    <ClassicChromeBanner title={displayTitle} />
  {:else if bannerConfig && graphic}
    <FujifilmFilmSimulationBanner config={bannerConfig} title={displayTitle} displayLabel={graphic.label} />
  {:else if graphic}
    <img
      src={graphic.src}
      alt={`${graphic.label} film simulation`}
      title={displayTitle}
      class="block aspect-square w-full rounded-2xl border border-black/10 object-cover shadow-sm dark:border-white/10"
      draggable="false"
    />
  {:else}
    <div
      class="flex min-h-32 w-full flex-col justify-end rounded-2xl border border-black/10 bg-linear-to-br from-neutral-100 to-neutral-300 p-5 shadow-sm dark:border-white/10 dark:from-neutral-700 dark:to-neutral-950"
    >
      <p class="text-xs font-semibold tracking-[0.2em] text-immich-fg/60 uppercase dark:text-immich-dark-fg/60">
        {$t('fuji_develop_film_simulation')}
      </p>
      <p class="mt-1 text-xl font-medium text-immich-fg dark:text-immich-dark-fg">{displayTitle}</p>
    </div>
  {/if}
{/snippet}

<div data-testid={canEdit ? 'fuji-raw-editor' : undefined}>
  <figure
    class={isVectorBanner ? '-mx-6 w-[calc(100%+3rem)] py-4' : 'w-full py-4'}
    data-testid="film-simulation-graphic"
  >
    {#if canEdit}
      <button
        type="button"
        class="block w-full cursor-pointer rounded-2xl text-start outline-offset-2 focus-visible:outline-2 focus-visible:outline-primary"
        aria-label={$t('fuji_develop_change_simulation')}
        aria-expanded={selectorOpen}
        onclick={() => (selectorOpen = !selectorOpen)}
        disabled={controlsDisabled}
      >
        {@render simulationGraphic()}
      </button>
    {:else}
      {@render simulationGraphic()}
    {/if}
  </figure>

  {#if canEdit}
    <div class="pb-5">
      <div class="mb-2 flex items-center justify-between gap-3">
        <div class="min-w-0">
          <p class="truncate text-sm font-medium text-immich-fg dark:text-immich-dark-fg">{selectedGraphic.label}</p>
          <p class="truncate text-xs text-immich-fg/60 dark:text-immich-dark-fg/60">
            {$t('fuji_develop_as_shot', {
              values: { simulation: getFilmSimulationBySlug(getAsShotFujiProfileSlug(resolvedAsShotFilmMode)).label },
            })}
          </p>
        </div>
        <button
          type="button"
          class="shrink-0 rounded-full border border-black/10 px-3 py-1.5 text-xs font-medium hover:bg-immich-primary/10 disabled:opacity-50 dark:border-white/10 dark:hover:bg-immich-dark-primary/20"
          onclick={() => (selectorOpen = !selectorOpen)}
          disabled={controlsDisabled}
        >
          {$t('fuji_develop_choose')}
        </button>
      </div>

      {#if selectorOpen}
        <div
          class="mb-3 max-h-64 overflow-y-auto rounded-xl border border-black/10 bg-white p-1 shadow-lg dark:border-white/10 dark:bg-immich-dark-bg"
          data-testid="film-simulation-selector"
        >
          {#each FUJI_FILM_SIMULATIONS as simulation (simulation.slug)}
            <button
              type="button"
              class={[
                'flex w-full items-center justify-between rounded-lg px-3 py-2 text-start text-sm hover:bg-immich-primary/10 disabled:opacity-50 dark:hover:bg-immich-dark-primary/20',
                { 'bg-immich-primary/10 dark:bg-immich-dark-primary/20': profileSlug === simulation.slug },
              ]}
              aria-pressed={profileSlug === simulation.slug}
              onclick={() => selectProfile(simulation.slug)}
              disabled={controlsDisabled}
            >
              <span>{simulation.label}</span>
              {#if profileSlug === simulation.slug}
                <span aria-hidden="true" class="text-primary">✓</span>
              {/if}
            </button>
          {/each}
        </div>
      {/if}

      <details
        class="rounded-xl border border-black/10 dark:border-white/10"
        bind:open={levelsOpen}
        data-testid="fuji-develop-levels"
      >
        <summary
          class="flex cursor-pointer list-none items-center justify-between px-3 py-2.5 text-sm font-medium [&::-webkit-details-marker]:hidden"
        >
          <span>{$t('fuji_develop_levels')}</span>
          <span aria-hidden="true" class="text-xs text-immich-fg/60 dark:text-immich-dark-fg/60"
            >{levelsOpen ? '−' : '+'}</span
          >
        </summary>
        <div class="border-t border-black/10 p-3 dark:border-white/10">
          <DetailPanelDevelopSlider
            id="fuji-exposure"
            label={$t('fuji_develop_exposure')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.exposure.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.exposure.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.exposure.step}
            bind:value={settings.exposure}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />
          <DetailPanelDevelopSlider
            id="fuji-contrast"
            label={$t('fuji_develop_contrast')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.contrast.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.contrast.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.contrast.step}
            bind:value={settings.contrast}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />
          <DetailPanelDevelopSlider
            id="fuji-highlights"
            label={$t('fuji_develop_highlights')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.highlights.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.highlights.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.highlights.step}
            bind:value={settings.highlights}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />
          <DetailPanelDevelopSlider
            id="fuji-shadows"
            label={$t('fuji_develop_shadows')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.shadows.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.shadows.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.shadows.step}
            bind:value={settings.shadows}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />
          <DetailPanelDevelopSlider
            id="fuji-whites"
            label={$t('fuji_develop_whites')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.whites.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.whites.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.whites.step}
            bind:value={settings.whites}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />
          <DetailPanelDevelopSlider
            id="fuji-blacks"
            label={$t('fuji_develop_blacks')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.blacks.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.blacks.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.blacks.step}
            bind:value={settings.blacks}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />

          <div class="my-2 border-t border-black/5 dark:border-white/5"></div>

          <div class="grid min-h-9 grid-cols-[4.5rem_minmax(0,1fr)_3.75rem] items-center gap-2">
            <label for="fuji-temperature" class="text-xs text-immich-fg/75 dark:text-immich-dark-fg/75">
              {$t('fuji_develop_temperature')}
            </label>
            <input
              id="fuji-temperature"
              type="range"
              min={FUJI_DEVELOP_CONTROL_CONFIG.temperature.minimum}
              max={FUJI_DEVELOP_CONTROL_CONFIG.temperature.maximum}
              step={FUJI_DEVELOP_CONTROL_CONFIG.temperature.step}
              value={settings.temperature ?? 6500}
              oninput={(event) => {
                settings.temperature = Number(event.currentTarget.value);
                queueDraftPreview();
              }}
              disabled={controlsDisabled}
              class="min-w-0 accent-primary"
            />
            <input
              aria-label={$t('fuji_develop_temperature_value')}
              type="number"
              min={FUJI_DEVELOP_CONTROL_CONFIG.temperature.minimum}
              max={FUJI_DEVELOP_CONTROL_CONFIG.temperature.maximum}
              step={FUJI_DEVELOP_CONTROL_CONFIG.temperature.step}
              value={settings.temperature ?? ''}
              placeholder={$t('fuji_develop_as_shot_short')}
              onchange={(event) => setNullableSetting('temperature', event.currentTarget.value)}
              disabled={controlsDisabled}
              class="h-7 w-15 rounded-md border border-black/10 bg-gray-100 px-1.5 text-right text-xs tabular-nums outline-hidden focus:border-primary dark:border-white/10 dark:bg-gray-800"
            />
          </div>
          <div class="grid min-h-9 grid-cols-[4.5rem_minmax(0,1fr)_3.75rem] items-center gap-2">
            <label for="fuji-tint" class="text-xs text-immich-fg/75 dark:text-immich-dark-fg/75">
              {$t('fuji_develop_tint')}
            </label>
            <input
              id="fuji-tint"
              type="range"
              min={FUJI_DEVELOP_CONTROL_CONFIG.tint.minimum}
              max={FUJI_DEVELOP_CONTROL_CONFIG.tint.maximum}
              step={FUJI_DEVELOP_CONTROL_CONFIG.tint.step}
              value={settings.tint ?? 0}
              oninput={(event) => {
                settings.tint = Number(event.currentTarget.value);
                queueDraftPreview();
              }}
              disabled={controlsDisabled}
              class="min-w-0 accent-primary"
            />
            <input
              aria-label={$t('fuji_develop_tint_value')}
              type="number"
              min={FUJI_DEVELOP_CONTROL_CONFIG.tint.minimum}
              max={FUJI_DEVELOP_CONTROL_CONFIG.tint.maximum}
              step={FUJI_DEVELOP_CONTROL_CONFIG.tint.step}
              value={settings.tint ?? ''}
              placeholder={$t('fuji_develop_as_shot_short')}
              onchange={(event) => setNullableSetting('tint', event.currentTarget.value)}
              disabled={controlsDisabled}
              class="h-7 w-15 rounded-md border border-black/10 bg-gray-100 px-1.5 text-right text-xs tabular-nums outline-hidden focus:border-primary dark:border-white/10 dark:bg-gray-800"
            />
          </div>

          <div class="my-2 border-t border-black/5 dark:border-white/5"></div>

          <DetailPanelDevelopSlider
            id="fuji-vibrance"
            label={$t('fuji_develop_vibrance')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.vibrance.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.vibrance.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.vibrance.step}
            bind:value={settings.vibrance}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />
          <DetailPanelDevelopSlider
            id="fuji-saturation"
            label={$t('fuji_develop_saturation')}
            minimum={FUJI_DEVELOP_CONTROL_CONFIG.saturation.minimum}
            maximum={FUJI_DEVELOP_CONTROL_CONFIG.saturation.maximum}
            step={FUJI_DEVELOP_CONTROL_CONFIG.saturation.step}
            bind:value={settings.saturation}
            disabled={controlsDisabled}
            onValueChange={queueDraftPreview}
          />

          <button
            type="button"
            class="mt-2 text-xs text-primary hover:underline disabled:opacity-50"
            onclick={() => {
              settings.temperature = null;
              settings.tint = null;
              queueDraftPreview();
            }}
            disabled={controlsDisabled || (settings.temperature === null && settings.tint === null)}
          >
            {$t('fuji_develop_use_as_shot_white_balance')}
          </button>
        </div>
      </details>

      {#if isLoading}
        <p class="mt-2 text-xs text-immich-fg/60 dark:text-immich-dark-fg/60">{$t('fuji_develop_loading')}</p>
      {:else if loadError}
        <p class="mt-2 text-xs text-red-600 dark:text-red-400">{loadError}</p>
      {:else if renderState === 'pending'}
        <p class="mt-2 text-xs text-amber-700 dark:text-amber-300">{applyError}</p>
      {:else if applyError}
        <p class="mt-2 text-xs text-red-600 dark:text-red-400">{applyError}</p>
      {:else if renderState === 'rendering'}
        <p class="mt-2 text-xs text-immich-fg/60 dark:text-immich-dark-fg/60">{$t('fuji_develop_rendering')}</p>
      {:else if previewError}
        <p class="mt-2 text-xs text-red-600 dark:text-red-400">{previewError}</p>
      {:else if isPreviewing}
        <p class="mt-2 text-xs text-immich-fg/60 dark:text-immich-dark-fg/60">
          {$t('fuji_develop_preview_rendering')}
        </p>
      {:else if previewState === 'ready'}
        <p class="mt-2 text-xs text-amber-700 dark:text-amber-300">{$t('fuji_develop_preview_ready')}</p>
      {:else if hasUnsavedChanges}
        <p class="mt-2 text-xs text-amber-700 dark:text-amber-300">{$t('fuji_develop_unsaved')}</p>
      {:else if renderState === 'ready'}
        <p class="mt-2 text-xs text-immich-fg/60 dark:text-immich-dark-fg/60">{$t('fuji_develop_ready')}</p>
      {/if}

      <div class="mt-3 flex gap-2">
        <button
          type="button"
          class="flex-1 rounded-full bg-immich-primary px-4 py-2 text-sm font-semibold text-white hover:bg-immich-primary/90 disabled:cursor-not-allowed disabled:opacity-50 dark:bg-immich-dark-primary dark:text-black"
          onclick={applyDevelop}
          disabled={isLoading || isApplying || Boolean(loadError) || !hasUnsavedChanges}
          data-testid="fuji-develop-apply"
        >
          {isApplying ? $t('fuji_develop_rendering') : $t('fuji_develop_render_full')}
        </button>
        <button
          type="button"
          class="rounded-full border border-black/15 px-4 py-2 text-sm font-medium hover:bg-black/5 disabled:cursor-not-allowed disabled:opacity-50 dark:border-white/15 dark:hover:bg-white/5"
          onclick={resetDevelop}
          disabled={isLoading || isApplying || Boolean(loadError)}
          data-testid="fuji-develop-reset"
        >
          {$t('reset')}
        </button>
      </div>
    </div>
  {/if}
</div>
