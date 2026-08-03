import { AssetEditAction, editAsset, getAssetEdits, type AssetEditActionItemResponseDto } from '@immich/sdk';
import { fireEvent, render, waitFor } from '@testing-library/svelte';
import { init, register, waitLocale } from 'svelte-i18n';
import {
  createFujiDevelopParameters,
  defaultFujiDevelopSettings,
  prepareFujiDevelopPreview,
  renderFujiDevelopPreview,
} from '$lib/utils/fuji-develop';
import { assetFactory } from '@test-data/factories/asset-factory';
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

vi.mock('$lib/utils/fuji-develop', async (importOriginal) => {
  const original = await importOriginal<typeof import('$lib/utils/fuji-develop')>();
  return {
    ...original,
    prepareFujiDevelopPreview: vi.fn(),
    renderFujiDevelopPreview: vi.fn(),
  };
});

vi.mock('$lib/stores/websocket', () => ({
  waitForWebsocketEvent: vi.fn((event: string, predicate?: (value: never) => boolean) => {
    const value = event === 'AssetEditReadyV2' ? websocketMock.ready : websocketMock.failed;
    if (value && predicate?.(value as never)) {
      return Promise.resolve([value]);
    }
    return new Promise(() => undefined);
  }),
}));

const rawAsset = (id = 'raw-id', filmMode = 'Classic Chrome') =>
  assetFactory.build({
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

const setReadyEvent = (
  sourceAssetId: string,
  editAssetId: string,
  profileSlug: Parameters<typeof createFujiDevelopParameters>[0] = 'velvia-vivid',
) => {
  websocketMock.ready = {
    sourceAssetId,
    asset: { id: editAssetId, thumbhash: 'rendered-thumbhash', width: 7728, height: 5152, isEdited: true },
    edit: [editAction(profileSlug)],
  };
};

describe('DetailPanelFilmSimulation', () => {
  beforeAll(async () => {
    await init({ fallbackLocale: 'en-US' });
    register('en-US', () => import('$i18n/en.json'));
    await waitLocale('en-US');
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

  it('renders Classic Chrome as a code-native vector banner', () => {
    const { baseElement } = render(DetailPanelFilmSimulation, { filmMode: 'Classic Chrome' });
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
  ])('renders %s as a code-native identity banner', (filmMode) => {
    const { baseElement } = render(DetailPanelFilmSimulation, { filmMode });
    const figure = baseElement.querySelector('[data-testid="film-simulation-graphic"]');

    expect(figure?.querySelector(':scope svg')).not.toBeNull();
    expect(figure?.querySelector(':scope img')).toBeNull();
    expect(figure?.querySelectorAll(':scope .vertical-detents line')).toHaveLength(25);
    expect(figure?.querySelectorAll(':scope .bottom-ticks line')).toHaveLength(27);
    expect(figure?.querySelector(':scope .horizontal-detent-highlight')).toBeNull();
  });

  it('falls back to a text badge for an unknown film simulation', () => {
    const { getByText } = render(DetailPanelFilmSimulation, { filmMode: 'Future Film Mode' });
    expect(getByText('Future Film Mode')).toBeTruthy();
  });

  it('keeps the EXIF banner read-only for viewers who cannot edit the asset', () => {
    const raw = rawAsset('raw-id', 'Nostalgic Neg.');
    const { queryByTestId } = render(DetailPanelFilmSimulation, {
      filmMode: 'Nostalgic Neg.',
      asset: raw,
      sourceAsset: raw,
      isOwner: false,
    });

    expect(queryByTestId('fuji-raw-editor')).toBeNull();
    expect(getAssetEdits).not.toHaveBeenCalled();
    expect(prepareFujiDevelopPreview).not.toHaveBeenCalled();
  });

  it('keeps a selected RAW banner on its own EXIF even when a mapped edit exists', async () => {
    const raw = rawAsset();
    const editJpeg = assetFactory.build({ id: 'edit-id', originalFileName: 'anything-at-all.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: editJpeg.id, edits: [editAction('reala-ace-v2')] });

    const { baseElement, findByText, findByTestId } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    expect(await findByTestId('fuji-raw-editor')).toBeTruthy();
    expect(await findByText('REALA ACE')).toBeTruthy();
    expect(getAssetEdits).toHaveBeenCalledOnce();
    expect(getAssetEdits).toHaveBeenCalledWith({ id: raw.id });
    expect(prepareFujiDevelopPreview).toHaveBeenCalledWith({ sourceAssetId: raw.id, signal: expect.any(AbortSignal) });
    const figure = baseElement.querySelector('[data-testid="film-simulation-graphic"]');
    expect(figure?.querySelector(':scope .classic-chrome-monogram')?.textContent).toBe('CC');
    expect(figure?.querySelector('title')?.textContent).toBe('Classic Chrome');
  });

  it('keeps an ordinary JPEG banner on the filmMode passed for that selected asset', async () => {
    const raw = rawAsset();
    const ordinaryJpeg = assetFactory.build({ id: 'ordinary-id', originalFileName: 'ordinary.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: 'edit-id', edits: [editAction('reala-ace-v2')] });

    const { baseElement, findByText, getByTestId } = render(DetailPanelFilmSimulation, {
      filmMode: 'Velvia/Vivid',
      asShotFilmMode: 'Classic Chrome',
      asset: ordinaryJpeg,
      sourceAsset: raw,
      isOwner: true,
    });

    expect(await findByText('REALA ACE')).toBeTruthy();
    expect(await findByText('As shot: CLASSIC CHROME')).toBeTruthy();
    const figure = baseElement.querySelector('[data-testid="film-simulation-graphic"]');
    expect(figure?.querySelector('title')?.textContent).toBe('Velvia/Vivid');

    await waitFor(() => expect(getByTestId('fuji-develop-reset')).not.toBeDisabled());
    await fireEvent.click(getByTestId('fuji-develop-reset'));
    await waitFor(() => expect(renderFujiDevelopPreview).toHaveBeenCalledOnce());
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
    const editJpeg = assetFactory.build({ id: 'edit-id', originalFileName: 'developed.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: editJpeg.id, edits: [editAction('reala-ace-v2')] });

    const { baseElement } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: editJpeg,
      sourceAsset: raw,
      isOwner: true,
    });

    await waitFor(() =>
      expect(
        baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent,
      ).toBe('REALA ACE'),
    );
  });

  it('reverts a displayed preview banner when a later preview fails', async () => {
    const raw = rawAsset();
    const onPreviewed = vi.fn();
    const onPreviewCleared = vi.fn();
    const { baseElement, getByRole, getByText } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
      onPreviewed,
      onPreviewCleared,
    });

    await waitFor(() => expect(getByRole('button', { name: 'Choose' })).not.toBeDisabled());
    await fireEvent.click(getByRole('button', { name: 'Choose' }));
    await fireEvent.click(getByText('Velvia / Vivid'));
    await waitFor(() =>
      expect(baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Velvia / Vivid',
      ),
    );

    vi.mocked(renderFujiDevelopPreview).mockRejectedValueOnce(new Error('preview failed'));
    await fireEvent.click(getByRole('button', { name: 'Choose' }));
    await fireEvent.click(getByText('REALA ACE'));

    await waitFor(() => expect(onPreviewCleared).toHaveBeenCalledWith(raw.id));
    await waitFor(() =>
      expect(baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Classic Chrome',
      ),
    );
  });

  it('drops the last displayed preview banner when the selected asset changes', async () => {
    const raw = rawAsset();
    const nextRaw = rawAsset('next-raw-id', 'Nostalgic Neg.');
    const onPreviewed = vi.fn();
    const { baseElement, getByRole, getByText, rerender } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
      onPreviewed,
    });

    await waitFor(() => expect(getByRole('button', { name: 'Choose' })).not.toBeDisabled());
    await fireEvent.click(getByRole('button', { name: 'Choose' }));
    await fireEvent.click(getByText('Velvia / Vivid'));
    await waitFor(() =>
      expect(baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent).toBe(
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
    await waitFor(() =>
      expect(baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Nostalgic Neg.',
      ),
    );
  });

  it('keeps editing available when an older sidecar cannot prepare a warm cache', async () => {
    const raw = rawAsset();
    vi.mocked(prepareFujiDevelopPreview).mockRejectedValue(new Error('prepare endpoint unavailable'));

    const { getByRole } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    await waitFor(() => expect(getByRole('button', { name: 'Choose' })).not.toBeDisabled());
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

    const { baseElement, findByTestId, getByRole, getByText } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
      onDeveloped,
      onPreviewed,
    });

    expect(await findByTestId('fuji-develop-levels')).toBeTruthy();
    await waitFor(() => expect(getByRole('button', { name: 'Choose' })).not.toBeDisabled());
    await fireEvent.click(getByRole('button', { name: 'Choose' }));
    await fireEvent.click(getByText('Velvia / Vivid'));

    await waitFor(() => expect(renderFujiDevelopPreview).toHaveBeenCalledOnce());
    expect(editAsset).not.toHaveBeenCalled();
    expect(baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent).toBe(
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
    await waitFor(() =>
      expect(onPreviewed).toHaveBeenCalledWith(
        expect.objectContaining({ sourceAssetId: raw.id, width: 1440, height: 960 }),
      ),
    );
    await waitFor(() =>
      expect(baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Velvia / Vivid',
      ),
    );

    await fireEvent.click(getByRole('button', { name: 'Render full resolution' }));
    await waitFor(() => expect(editAsset).toHaveBeenCalledOnce());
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
    await waitFor(() => expect(onDeveloped).toHaveBeenCalledWith({ sourceAssetId: raw.id, editAssetId: 'edit-id' }));
    await waitFor(() =>
      expect(baseElement.querySelector('[data-testid="film-simulation-graphic"] title')?.textContent).toBe(
        'Classic Chrome',
      ),
    );
  });

  it('debounces level changes into a preview without publishing an edit JPEG', async () => {
    const raw = rawAsset();

    const { findByTestId, getByLabelText } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    await fireEvent.click(await findByTestId('fuji-develop-levels'));
    await fireEvent.input(getByLabelText('Exposure'), { target: { value: '0.75' } });
    await fireEvent.input(getByLabelText('Exposure'), { target: { value: '1.25' } });

    await waitFor(() => expect(renderFujiDevelopPreview).toHaveBeenCalledOnce());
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
    const editJpeg = assetFactory.build({ id: 'edit-id', originalFileName: 'developed.jpg' });
    vi.mocked(getAssetEdits).mockResolvedValue({ assetId: editJpeg.id, edits: [editAction('reala-ace-v2')] });
    setReadyEvent(raw.id, editJpeg.id);

    const { getByRole, getByText } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: editJpeg,
      sourceAsset: raw,
      isOwner: true,
    });

    await waitFor(() => expect(getByRole('button', { name: 'Choose' })).not.toBeDisabled());
    await fireEvent.click(getByRole('button', { name: 'Choose' }));
    await fireEvent.click(getByText('Velvia / Vivid'));
    await fireEvent.click(getByRole('button', { name: 'Render full resolution' }));

    await waitFor(() => expect(editAsset).toHaveBeenCalledOnce());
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

    const { getByRole, getByText } = render(DetailPanelFilmSimulation, {
      filmMode: 'Classic Chrome',
      asset: raw,
      sourceAsset: raw,
      isOwner: true,
    });

    await waitFor(() => expect(getByRole('button', { name: 'Choose' })).not.toBeDisabled());
    await fireEvent.click(getByRole('button', { name: 'Choose' }));
    await fireEvent.click(getByText('Velvia / Vivid'));
    await fireEvent.click(getByRole('button', { name: 'Render full resolution' }));

    await waitFor(() => expect(editAsset).toHaveBeenCalledOnce());
    expect(vi.mocked(editAsset).mock.calls[0][0].id).toBe(raw.id);
  });
});
