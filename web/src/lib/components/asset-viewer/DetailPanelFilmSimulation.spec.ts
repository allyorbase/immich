import en from '#i18n/en.json';
import {
  createFujiDevelopParameters,
  defaultFujiDevelopSettings,
  prepareFujiDevelopPreview,
  renderFujiDevelopPreview,
} from '#lib/utils/fuji-develop.ts';
import { factory } from '#test/unit/factories.ts';
import { AssetEditAction, editAsset, getAssetEdits, type AssetEditActionItemResponseDto } from '@immich/sdk';
import { addMessages, init } from 'svelte-i18n';
import { render } from 'vitest-browser-svelte';
import DetailPanelFilmSimulation from './DetailPanelFilmSimulation.svelte';

const websocketMock = vi.hoisted(() => ({
  ready: undefined as unknown,
  failed: undefined as unknown,
}));

vi.mock('@immich/sdk', async (importOriginal) => {
  const original = await importOriginal<typeof import('@immich/sdk')>();
  return {
    ...original,
    editAsset: vi.fn(),
    getAssetEdits: vi.fn(),
  };
});

vi.mock('#lib/utils/fuji-develop.ts', async (importOriginal) => {
  const original = await importOriginal<typeof import('#lib/utils/fuji-develop.ts')>();
  return {
    ...original,
    prepareFujiDevelopPreview: vi.fn(),
    renderFujiDevelopPreview: vi.fn(),
  };
});

vi.mock('#lib/stores/websocket.ts', () => ({
  waitForWebsocketEvent: vi.fn((event: string, predicate?: (value: never) => boolean) => {
    const value = event === 'AssetEditReadyV2' ? websocketMock.ready : websocketMock.failed;
    if (value && predicate?.(value as never)) {
      return Promise.resolve([value]);
    }
    return new Promise(() => undefined);
  }),
}));

const rawAsset = (id = 'raw-id', filmMode = 'Classic Chrome') =>
  factory.asset({
    id,
    originalFileName: `${id}.RAF`,
    originalPath: `/photos/${id}.RAF`,
    isOffline: false,
    exifInfo: { make: 'FUJIFILM', model: 'X-T5', filmMode },
  });

const editAction = (
  profileSlug: Parameters<typeof createFujiDevelopParameters>[0],
): AssetEditActionItemResponseDto => ({
  id: 'fuji-edit-action-id',
  action: AssetEditAction.FujiDevelop,
  parameters: createFujiDevelopParameters(
    profileSlug,
    defaultFujiDevelopSettings(),
  ) as unknown as AssetEditActionItemResponseDto['parameters'],
});

const setReadyEvent = (sourceAssetId: string, editAssetId: string) => {
  websocketMock.ready = {
    sourceAssetId,
    asset: { id: editAssetId, thumbhash: 'rendered-thumbhash', width: 7728, height: 5152, isEdited: true },
    edit: [editAction('velvia-vivid')],
  };
};

describe('DetailPanelFilmSimulation', () => {
  beforeAll(async () => {
    addMessages('en', en);
    await init({ fallbackLocale: 'en', initialLocale: 'en' });
  });

  beforeEach(() => {
    vi.clearAllMocks();
    websocketMock.ready = undefined;
    websocketMock.failed = undefined;
    vi.mocked(getAssetEdits).mockImplementation(({ id }) => Promise.resolve({ assetId: id, edits: [] }));
    vi.mocked(editAsset).mockResolvedValue({ assetId: 'edit-id', edits: [editAction('velvia-vivid')] });
    vi.mocked(prepareFujiDevelopPreview).mockResolvedValue();
    vi.mocked(renderFujiDevelopPreview).mockImplementation(({ sourceAssetId }) =>
      Promise.resolve({
        sourceAssetId,
        blob: new Blob(['preview'], { type: 'image/jpeg' }),
        width: 1440,
        height: 960,
        recipeRevision: 'a'.repeat(64),
      }),
    );
    setReadyEvent('raw-id', 'edit-id');
  });

  it('renders Classic Chrome as a code-native vector banner', async () => {
    const { baseElement } = await render(DetailPanelFilmSimulation, { filmMode: 'Classic Chrome' });
    const figure = baseElement.querySelector('[data-testid="film-simulation-graphic"]');

    expect(figure?.querySelector(':scope svg')).not.toBeNull();
    expect(figure?.querySelector(':scope img')).toBeNull();
    expect(figure?.querySelector(':scope .classic-chrome-monogram')?.textContent).toBe('CC');
    expect(figure?.querySelectorAll(':scope .vertical-detents line')).toHaveLength(25);
    expect(figure?.querySelectorAll(':scope .bottom-ticks line')).toHaveLength(27);
    expect(figure?.querySelector(':scope .horizontal-detent-highlight')).toBeNull();
  });

  it.each([
    'PROVIA/Standard',
    'Velvia/Vivid',
    'ASTIA/Soft',
    'REALA ACE',
    'Classic Neg.',
    'Nostalgic Neg.',
    'PRO Neg. Hi',
    'PRO Neg. Std',
    'ETERNA/Cinema',
    'ETERNA BLEACH BYPASS',
    'ACROS+Ye Filter',
    'MONOCHROME Red Filter',
    'SEPIA',
  ])('renders %s as a code-native identity banner', async (filmMode) => {
    const { baseElement } = await render(DetailPanelFilmSimulation, { filmMode });
    const figure = baseElement.querySelector('[data-testid="film-simulation-graphic"]');

    expect(figure?.querySelector(':scope svg')).not.toBeNull();
    expect(figure?.querySelector(':scope img')).toBeNull();
    expect(figure?.querySelectorAll(':scope .vertical-detents line')).toHaveLength(25);
    expect(figure?.querySelectorAll(':scope .bottom-ticks line')).toHaveLength(27);
    expect(figure?.querySelector(':scope .horizontal-detent-highlight')).toBeNull();
  });

  it('falls back to a text badge for an unknown film simulation', async () => {
    const { getByText } = await render(DetailPanelFilmSimulation, { filmMode: 'Future Film Mode' });
    await expect.element(getByText('Future Film Mode')).toBeInTheDocument();
  });

  it('keeps the EXIF banner read-only for viewers who cannot edit the asset', async () => {
    const raw = rawAsset('raw-id', 'Nostalgic Neg.');
    const { getByTestId } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Nostalgic Neg.',
      asset: raw,
      sourceAsset: raw,
      isOwner: false,
    });

    await expect.element(getByTestId('fuji-raw-editor')).not.toBeInTheDocument();
    expect(getAssetEdits).not.toHaveBeenCalled();
    expect(prepareFujiDevelopPreview).not.toHaveBeenCalled();
  });

  it('keeps a selected RAW banner on its own EXIF even when a mapped edit exists', async () => {
    const raw = rawAsset();
    const editJpeg = factory.asset({ id: 'edit-id', originalFileName: 'anything-at-all.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: editJpeg.id, edits: [editAction('reala-ace-v2')] });

    const { baseElement, getByText, getByTestId } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    await expect.element(getByTestId('fuji-raw-editor')).toBeInTheDocument();
    await expect.element(getByText('REALA ACE')).toBeInTheDocument();
    expect(getAssetEdits).toHaveBeenCalledOnce();
    expect(getAssetEdits).toHaveBeenCalledWith({ id: raw.id });
    expect(prepareFujiDevelopPreview).toHaveBeenCalledWith({ sourceAssetId: raw.id, signal: expect.any(AbortSignal) });
    const figure = baseElement.querySelector('[data-testid="film-simulation-graphic"]');
    expect(figure?.querySelector(':scope .classic-chrome-monogram')?.textContent).toBe('CC');
    expect(figure?.querySelector('title')?.textContent).toBe('Classic Chrome');
  });

  it('keeps an ordinary JPEG banner on the filmMode passed for that selected asset', async () => {
    const raw = rawAsset();
    const ordinaryJpeg = factory.asset({ id: 'ordinary-id', originalFileName: 'ordinary.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: 'edit-id', edits: [editAction('reala-ace-v2')] });

    const { baseElement, getByText, getByTestId } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Velvia/Vivid',
      asShotFilmMode: 'Classic Chrome',
      asset: ordinaryJpeg,
      sourceAsset: raw,
      isOwner: true,
    });

    await expect.element(getByText('REALA ACE')).toBeInTheDocument();
    await expect.element(getByText('As shot: CLASSIC CHROME')).toBeInTheDocument();
    const figure = baseElement.querySelector('[data-testid="film-simulation-graphic"]');
    expect(figure?.querySelector('title')?.textContent).toBe('Velvia/Vivid');

    await expect.element(getByTestId('fuji-develop-reset')).toBeEnabled();
    await getByTestId('fuji-develop-reset').click();
    await vi.waitFor(() => expect(renderFujiDevelopPreview).toHaveBeenCalledOnce());
    expect(vi.mocked(renderFujiDevelopPreview).mock.calls[0][0]).toMatchObject({
      edits: [
        {
          action: 'fuji_develop',
          parameters: { profileSlug: 'classic-chrome' },
        },
      ],
    });
  });

  it('shows the published recipe for the exact mapped Fuji edit JPEG', async () => {
    const raw = rawAsset();
    const editJpeg = factory.asset({ id: 'edit-id', originalFileName: 'developed.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: editJpeg.id, edits: [editAction('reala-ace-v2')] });

    const { baseElement } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: editJpeg,
      sourceAsset: raw,
      isOwner: true,
    });

    await vi.waitFor(() =>
      expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'REALA ACE',
      ),
    );
  });

  it('reverts a displayed preview banner when a later preview fails', async () => {
    const raw = rawAsset();
    const onPreviewed = vi.fn();
    const onPreviewCleared = vi.fn();
    const { baseElement, getByRole, getByText } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
      onPreviewed,
      onPreviewCleared,
    });

    await expect.element(getByRole('button', { name: 'Choose' })).toBeEnabled();
    await getByRole('button', { name: 'Choose' }).click();
    await getByText('Velvia / Vivid').click();
    await vi.waitFor(() =>
      expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Velvia / Vivid',
      ),
    );

    vi.mocked(renderFujiDevelopPreview).mockRejectedValueOnce(new Error('preview failed'));
    await getByRole('button', { name: 'Choose' }).click();
    await getByText('REALA ACE').click();

    await vi.waitFor(() => expect(onPreviewCleared).toHaveBeenCalledWith(raw.id));
    await vi.waitFor(() =>
      expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Classic Chrome',
      ),
    );
  });

  it('drops the last displayed preview banner when the selected asset changes', async () => {
    const raw = rawAsset();
    const nextRaw = rawAsset('next-raw-id', 'Nostalgic Neg.');
    const onPreviewed = vi.fn();
    const { baseElement, getByRole, getByText, rerender } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
      onPreviewed,
    });

    await expect.element(getByRole('button', { name: 'Choose' })).toBeEnabled();
    await getByRole('button', { name: 'Choose' }).click();
    await getByText('Velvia / Vivid').click();
    await vi.waitFor(() =>
      expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Velvia / Vivid',
      ),
    );

    await rerender({
      filmMode: 'Nostalgic Neg.',
      asset: nextRaw,
      sourceAsset: nextRaw,
      isOwner: true,
      onPreviewed,
    });
    await vi.waitFor(() =>
      expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Nostalgic Neg.',
      ),
    );
  });

  it('keeps editing available when an older sidecar cannot prepare a warm cache', async () => {
    const raw = rawAsset();
    vi.mocked(prepareFujiDevelopPreview).mockRejectedValue(new Error('prepare endpoint unavailable'));

    const { getByRole } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    await expect.element(getByRole('button', { name: 'Choose' })).toBeEnabled();
    expect(prepareFujiDevelopPreview).toHaveBeenCalledOnce();
  });

  it('previews a film simulation without publishing, then creates the edit JPEG only on full render', async () => {
    const raw = rawAsset();
    const onDeveloped = vi.fn();
    const onPreviewed = vi.fn();
    let resolvePreview!: (result: Awaited<ReturnType<typeof renderFujiDevelopPreview>>) => void;
    vi.mocked(renderFujiDevelopPreview).mockReturnValue(
      new Promise((resolve) => {
        resolvePreview = resolve;
      }),
    );
    setReadyEvent(raw.id, 'edit-id');

    const { baseElement, getByTestId, getByRole, getByText } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
      onDeveloped,
      onPreviewed,
    });

    await expect.element(getByTestId('fuji-develop-levels')).toBeInTheDocument();
    await expect.element(getByRole('button', { name: 'Choose' })).toBeEnabled();
    await getByRole('button', { name: 'Choose' }).click();
    await getByText('Velvia / Vivid').click();

    await vi.waitFor(() => expect(renderFujiDevelopPreview).toHaveBeenCalledOnce());
    expect(editAsset).not.toHaveBeenCalled();
    expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
      'Classic Chrome',
    );
    expect(vi.mocked(renderFujiDevelopPreview).mock.calls[0][0]).toMatchObject({
      sourceAssetId: raw.id,
      edits: [
        {
          action: 'fuji_develop',
          parameters: { profileSlug: 'velvia-vivid', processModel: 'lightroom-pv2012-independent-v6' },
        },
      ],
    });
    resolvePreview({
      sourceAssetId: raw.id,
      blob: new Blob(['preview'], { type: 'image/jpeg' }),
      width: 1440,
      height: 960,
      recipeRevision: 'a'.repeat(64),
    });
    await vi.waitFor(() =>
      expect(onPreviewed).toHaveBeenCalledWith(
        expect.objectContaining({ sourceAssetId: raw.id, width: 1440, height: 960 }),
      ),
    );
    await vi.waitFor(() =>
      expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Velvia / Vivid',
      ),
    );

    await getByRole('button', { name: 'Render full resolution' }).click();
    await vi.waitFor(() => expect(editAsset).toHaveBeenCalledOnce());
    expect(vi.mocked(editAsset).mock.calls[0][0]).toMatchObject({
      id: raw.id,
      assetEditsCreateDto: {
        edits: [
          {
            action: 'fuji_develop',
            parameters: { profileSlug: 'velvia-vivid', processModel: 'lightroom-pv2012-independent-v6' },
          },
        ],
      },
    });
    await vi.waitFor(() => expect(onDeveloped).toHaveBeenCalledWith({ sourceAssetId: raw.id, editAssetId: 'edit-id' }));
    await vi.waitFor(() =>
      expect(baseElement.querySelector(':scope [data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Classic Chrome',
      ),
    );
  });

  it('debounces level changes into a preview without publishing an edit JPEG', async () => {
    const raw = rawAsset();

    const { getByTestId, getByLabelText } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    await getByTestId('fuji-develop-levels').click();
    const exposure = getByLabelText('Exposure').element() as HTMLInputElement;
    exposure.value = '0.75';
    exposure.dispatchEvent(new Event('input', { bubbles: true }));
    exposure.value = '1.25';
    exposure.dispatchEvent(new Event('input', { bubbles: true }));

    await vi.waitFor(() => expect(renderFujiDevelopPreview).toHaveBeenCalledOnce());
    expect(editAsset).not.toHaveBeenCalled();
    expect(vi.mocked(renderFujiDevelopPreview).mock.calls[0][0]).toMatchObject({
      sourceAssetId: raw.id,
      edits: [
        {
          action: 'fuji_develop',
          parameters: { exposure: 1.25 },
        },
      ],
    });
  });

  it('reuses the same published edit JPEG while authorizing further changes through the RAW', async () => {
    const raw = rawAsset();
    const editJpeg = factory.asset({ id: 'edit-id', originalFileName: 'developed.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: editJpeg.id, edits: [editAction('reala-ace-v2')] });
    setReadyEvent(raw.id, editJpeg.id);

    const { getByRole, getByText } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: editJpeg,
      sourceAsset: raw,
      isOwner: true,
    });

    await expect.element(getByRole('button', { name: 'Choose' })).toBeEnabled();
    await getByRole('button', { name: 'Choose' }).click();
    await getByText('Velvia / Vivid').click();
    await getByRole('button', { name: 'Render full resolution' }).click();

    await vi.waitFor(() => expect(editAsset).toHaveBeenCalledOnce());
    expect(vi.mocked(editAsset).mock.calls[0][0].id).toBe(raw.id);
  });

  it('retries a failed first render through the RAW while reusing its durable reserved JPEG ID', async () => {
    const raw = rawAsset();
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: 'reserved-edit-id', edits: [] });
    vi.mocked(editAsset).mockResolvedValue({
      assetId: 'reserved-edit-id',
      edits: [editAction('velvia-vivid')],
    });
    setReadyEvent(raw.id, 'reserved-edit-id');

    const { getByRole, getByText } = await render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    await expect.element(getByRole('button', { name: 'Choose' })).toBeEnabled();
    await getByRole('button', { name: 'Choose' }).click();
    await getByText('Velvia / Vivid').click();
    await getByRole('button', { name: 'Render full resolution' }).click();

    await vi.waitFor(() => expect(editAsset).toHaveBeenCalledOnce());
    expect(vi.mocked(editAsset).mock.calls[0][0].id).toBe(raw.id);
  });
});
