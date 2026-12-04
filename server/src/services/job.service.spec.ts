import { AssetType, ImmichWorker, JobName, JobStatus, QueueName } from 'src/enum.js';
import { JobService } from 'src/services/job.service.js';
import type { JobItem } from 'src/types.js';
import { getAssetEditRevision } from 'src/utils/editor.js';
import { isRetryableAssetProcessingJob } from 'src/utils/job-retry.js';
import { AssetFactory } from 'test/factories/asset.factory.js';
import { newUuid } from 'test/small.factory.js';
import { ServiceMocks, newTestService } from 'test/utils.js';

describe(JobService.name, () => {
  let sut: JobService;
  let mocks: ServiceMocks;

  beforeEach(() => {
    ({ sut, mocks } = newTestService(JobService));

    mocks.config.getWorker.mockReturnValue(ImmichWorker.Microservices);
  });

  it('should work', () => {
    expect(sut).toBeDefined();
  });

  describe('onJobRun', () => {
    it.each([JobName.AssetExtractMetadata, JobName.AssetGenerateThumbnails] as const)(
      'rejects %s failures so the queue retries, without publishing success or follow-up jobs',
      async (name) => {
        const error = Object.assign(new Error('ENOENT: file not found'), { code: 'ENOENT' });
        const job: JobItem = { name, data: { id: 'asset-1', source: 'upload' } };
        mocks.job.run.mockRejectedValue(error);
        await expect(sut.onJobRun(QueueName.ThumbnailGeneration, job)).rejects.toBe(error);
        expect(mocks.event.emit).toHaveBeenCalledWith('JobError', { job, error });
        expect(mocks.event.emit).not.toHaveBeenCalledWith('JobSuccess', expect.anything());
        expect(mocks.event.emit).toHaveBeenCalledWith('JobComplete', QueueName.ThumbnailGeneration, job);
        expect(mocks.job.queueAll).not.toHaveBeenCalled();
        expect(mocks.websocket.clientSend).not.toHaveBeenCalled();
      },
    );

    it('retries a reported failure and normalizes thrown non-Error values', async () => {
      const job: JobItem = { name: JobName.AssetGenerateThumbnails, data: { id: 'asset-1' } };
      mocks.job.run.mockResolvedValueOnce(JobStatus.Failed);
      await expect(sut.onJobRun(QueueName.ThumbnailGeneration, job)).rejects.toThrow('reported failure');
      mocks.job.run.mockRejectedValueOnce('file unavailable');
      await expect(sut.onJobRun(QueueName.ThumbnailGeneration, job)).rejects.toThrow('file unavailable');
    });

    it('should queue metadata extraction when sidecar discovery is skipped', async () => {
      const job: JobItem = { name: JobName.SidecarCheck, data: { id: 'asset-1', source: 'upload' } };
      mocks.job.run.mockResolvedValue(JobStatus.Skipped);

      await sut.onJobRun(QueueName.Sidecar, job);

      expect(mocks.job.queue).toHaveBeenCalledExactlyOnceWith({
        name: JobName.AssetExtractMetadata,
        data: job.data,
      });
    });

    it('should process a successful job', async () => {
      mocks.job.run.mockResolvedValue(JobStatus.Success);

      const job: JobItem = { name: JobName.FileDelete, data: { files: ['path/to/file'] } };
      await sut.onJobRun(QueueName.BackgroundTask, job);

      expect(mocks.event.emit).toHaveBeenCalledWith('JobStart', QueueName.BackgroundTask, job);
      expect(mocks.event.emit).toHaveBeenCalledWith('JobSuccess', { job, response: JobStatus.Success });
      expect(mocks.event.emit).toHaveBeenCalledWith('JobComplete', QueueName.BackgroundTask, job);
      expect(mocks.logger.error).not.toHaveBeenCalled();
    });

    it('should notify the asset owner when edited derivative rendering throws', async () => {
      const asset = AssetFactory.create({ id: 'asset-1' });
      const job: JobItem = { name: JobName.AssetEditThumbnailGeneration, data: { id: asset.id } };
      mocks.job.run.mockRejectedValue(new Error('renderer failed'));
      mocks.asset.getById.mockResolvedValue(asset as never);
      mocks.assetEdit.getWithSyncInfo.mockResolvedValue([]);

      await expect(sut.onJobRun(QueueName.Editor, job)).rejects.toThrow('renderer failed');

      expect(mocks.websocket.clientSend).toHaveBeenCalledWith('AssetEditFailedV1', asset.ownerId, {
        assetId: asset.id,
        edit: [],
      });
    });

    it('should notify the asset owner when edited derivative rendering reports failure', async () => {
      const asset = AssetFactory.create({ id: 'asset-1' });
      const job: JobItem = { name: JobName.AssetEditThumbnailGeneration, data: { id: asset.id } };
      mocks.job.run.mockResolvedValue(JobStatus.Failed);
      mocks.asset.getById.mockResolvedValue(asset as never);
      mocks.assetEdit.getWithSyncInfo.mockResolvedValue([]);

      await sut.onJobRun(QueueName.Editor, job);

      expect(mocks.websocket.clientSend).toHaveBeenCalledWith('AssetEditFailedV1', asset.ownerId, {
        assetId: asset.id,
        edit: [],
      });
    });

    it('should correlate a failed Fuji edit JPEG render with its immutable RAW source', async () => {
      const sourceAssetId = newUuid();
      const sourceAsset = AssetFactory.create({ id: sourceAssetId, originalFileName: 'DXT00001.RAF' });
      const editAssetId = newUuid();
      const pendingEdits = [
        {
          id: newUuid(),
          assetId: editAssetId,
          sequence: 0,
          action: 'fuji_develop',
          parameters: {
            profileSlug: 'nostalgic-neg',
            processModel: 'lightroom-pv2012-independent-v6',
            exposure: 0,
            contrast: 0,
            highlights: 0,
            shadows: 0,
            whites: 0,
            blacks: 0,
            temperature: null,
            tint: null,
            vibrance: 0,
            saturation: 0,
          },
        },
      ];
      const revision = getAssetEditRevision(pendingEdits);
      const job: JobItem = {
        name: JobName.AssetEditThumbnailGeneration,
        data: { id: editAssetId, fujiSourceId: sourceAssetId, revision },
      };
      mocks.job.run.mockRejectedValue(new Error('renderer failed'));
      mocks.asset.getById.mockImplementation((id) =>
        Promise.resolve((id === sourceAssetId ? sourceAsset : undefined) as never),
      );
      mocks.asset.markFujiEditFailedIfCurrent.mockResolvedValue({
        sourceAssetId,
        editAssetId,
        pendingEdits: pendingEdits as never,
        requestedRevision: revision,
        publishedRevision: null,
        status: 'failed',
        lastError: 'render_failed',
        updateId: newUuid(),
        createdAt: new Date(),
        updatedAt: new Date(),
      });

      await expect(sut.onJobRun(QueueName.Editor, job)).rejects.toThrow('renderer failed');

      expect(mocks.asset.markFujiEditFailedIfCurrent).toHaveBeenCalledWith({
        editAssetId,
        requestedRevision: revision,
        errorCode: 'render_failed',
      });
      expect(mocks.assetEdit.getWithSyncInfo).not.toHaveBeenCalled();
      expect(mocks.websocket.clientSend).toHaveBeenCalledWith('AssetEditFailedV1', sourceAsset.ownerId, {
        assetId: editAssetId,
        sourceAssetId,
        edit: pendingEdits,
      });
      expect(mocks.websocket.clientSend).not.toHaveBeenCalledWith(
        'AssetEditReadyV2',
        expect.anything(),
        expect.anything(),
      );
    });

    it('should publish a successful Fuji edit JPEG event correlated with its RAW source', async () => {
      const sourceAssetId = newUuid();
      const editAsset = AssetFactory.create({ isEdited: true });
      const publishedEdits = [
        {
          id: newUuid(),
          assetId: editAsset.id,
          sequence: 0,
          action: 'fuji_develop',
          parameters: {
            profileSlug: 'nostalgic-neg',
            processModel: 'lightroom-pv2012-independent-v6',
            exposure: 0,
            contrast: 0,
            highlights: 0,
            shadows: 0,
            whites: 0,
            blacks: 0,
            temperature: null,
            tint: null,
            vibrance: 0,
            saturation: 0,
          },
        },
      ];
      const revision = getAssetEditRevision(publishedEdits);
      const job: JobItem = {
        name: JobName.AssetEditThumbnailGeneration,
        data: { id: editAsset.id, fujiSourceId: sourceAssetId, revision },
      };
      mocks.job.run.mockResolvedValue(JobStatus.Success);
      mocks.asset.getById.mockResolvedValue(editAsset as never);
      mocks.asset.getFujiEditByEditAssetId.mockResolvedValue({
        sourceAssetId,
        editAssetId: editAsset.id,
        pendingEdits: null,
        requestedRevision: null,
        publishedRevision: revision,
        status: 'ready',
        lastError: null,
        updateId: newUuid(),
        createdAt: new Date(),
        updatedAt: new Date(),
      });
      mocks.assetEdit.getWithSyncInfo.mockResolvedValue(publishedEdits as never);

      await sut.onJobRun(QueueName.Editor, job);

      expect(mocks.websocket.clientSend).toHaveBeenCalledWith('AssetEditReadyV2', editAsset.ownerId, {
        asset: expect.objectContaining({ id: editAsset.id, isEdited: true }),
        sourceAssetId,
        edit: publishedEdits,
      });
      expect(mocks.websocket.clientSend).not.toHaveBeenCalledWith(
        'AssetEditFailedV1',
        expect.anything(),
        expect.anything(),
      );
    });

    it('should not report a superseded Fuji render as the current request failure', async () => {
      const sourceAssetId = newUuid();
      const editAssetId = newUuid();
      const staleRevision = getAssetEditRevision([{ id: newUuid() }]);
      const job: JobItem = {
        name: JobName.AssetEditThumbnailGeneration,
        data: {
          id: editAssetId,
          fujiSourceId: sourceAssetId,
          revision: staleRevision,
        },
      };
      mocks.job.run.mockRejectedValue(new Error('stale renderer failed'));
      mocks.asset.markFujiEditFailedIfCurrent.mockResolvedValue(undefined);

      await expect(sut.onJobRun(QueueName.Editor, job)).rejects.toThrow('stale renderer failed');

      expect(mocks.asset.markFujiEditFailedIfCurrent).toHaveBeenCalledWith({
        editAssetId,
        requestedRevision: staleRevision,
        errorCode: 'render_failed',
      });
      expect(mocks.websocket.clientSend).not.toHaveBeenCalledWith(
        'AssetEditFailedV1',
        expect.anything(),
        expect.anything(),
      );
    });

    it('should emit JobError and rethrow when a job handler throws', async () => {
      const error = new Error('Job execution failed');
      mocks.job.run.mockRejectedValue(error);

      const job: JobItem = { name: JobName.FileDelete, data: { files: ['path/to/file'] } };
      await expect(sut.onJobRun(QueueName.BackgroundTask, job)).rejects.toThrow(error);

      expect(mocks.event.emit).toHaveBeenCalledWith('JobStart', QueueName.BackgroundTask, job);
      expect(mocks.event.emit).toHaveBeenCalledWith('JobError', { job, error });
      expect(mocks.event.emit).toHaveBeenCalledWith('JobComplete', QueueName.BackgroundTask, job);
      expect(mocks.event.emit).not.toHaveBeenCalledWith('JobSuccess', expect.anything());
    });

    it.each([JobStatus.Success, JobStatus.Skipped])(
      'should queue metadata extraction after a %s sidecar check and preserve its source',
      async (status) => {
        mocks.job.run.mockResolvedValue(status);
        const job: JobItem = { name: JobName.SidecarCheck, data: { id: 'asset-1', source: 'upload' } };

        await sut.onJobRun(QueueName.Sidecar, job);

        expect(mocks.job.queue).toHaveBeenCalledExactlyOnceWith({
          name: JobName.AssetExtractMetadata,
          data: { id: 'asset-1', source: 'upload' },
        });
        expect(mocks.job.queueAll).not.toHaveBeenCalled();
      },
    );

    it('should not queue metadata extraction after a failed sidecar check', async () => {
      mocks.job.run.mockResolvedValue(JobStatus.Failed);

      await sut.onJobRun(QueueName.Sidecar, { name: JobName.SidecarCheck, data: { id: 'asset-1', source: 'upload' } });

      expect(mocks.job.queue).not.toHaveBeenCalled();
      expect(mocks.job.queueAll).not.toHaveBeenCalled();
    });

    const tests: Array<{ item: JobItem; jobs: JobName[]; stub?: any }> = [
      {
        item: { name: JobName.StorageTemplateMigrationSingle, data: { id: 'asset-1', source: 'upload' } },
        jobs: [JobName.AssetGenerateThumbnails],
      },
      {
        item: { name: JobName.StorageTemplateMigrationSingle, data: { id: 'asset-1' } },
        jobs: [],
      },
      {
        item: { name: JobName.PersonGenerateThumbnail, data: { ownerId: 'owner-1', personGroupId: 'person-group-1' } },
        jobs: [],
      },
      {
        item: { name: JobName.AssetGenerateThumbnails, data: { id: 'asset-1' } },
        jobs: [],
        stub: [AssetFactory.create({ id: 'asset-1' })],
      },
      {
        item: { name: JobName.AssetGenerateThumbnails, data: { id: 'asset-1' } },
        jobs: [],
        stub: [AssetFactory.create({ id: 'asset-1', type: AssetType.Video })],
      },
      {
        item: { name: JobName.AssetGenerateThumbnails, data: { id: 'asset-1', source: 'upload' } },
        jobs: [JobName.SmartSearch, JobName.AssetDetectFaces, JobName.Ocr],
        stub: [AssetFactory.create({ id: 'asset-1', livePhotoVideoId: newUuid() })],
      },
      {
        item: { name: JobName.AssetGenerateThumbnails, data: { id: 'asset-1', source: 'upload' } },
        jobs: [JobName.SmartSearch, JobName.AssetDetectFaces, JobName.Ocr, JobName.AssetEncodeVideo],
        stub: [AssetFactory.create({ id: 'asset-1', type: AssetType.Video })],
      },
      {
        item: { name: JobName.SmartSearch, data: { id: 'asset-1' } },
        jobs: [],
      },
      {
        item: { name: JobName.AssetDetectFaces, data: { id: 'asset-1' } },
        jobs: [],
      },
      {
        item: { name: JobName.FacialRecognition, data: { id: 'asset-1' } },
        jobs: [],
      },
    ];

    for (const { item, jobs, stub } of tests) {
      it(`should queue ${jobs.length} jobs when a ${item.name} job finishes successfully`, async () => {
        if (stub) {
          mocks.asset.getById.mockResolvedValue(stub[0]);
          mocks.asset.getByIdsWithAllRelationsButStacks.mockResolvedValue(stub);
        }

        mocks.job.run.mockResolvedValue(JobStatus.Success);

        await sut.onJobRun(QueueName.BackgroundTask, item);

        if (jobs.length > 1) {
          expect(mocks.job.queueAll).toHaveBeenCalledWith(
            jobs.map((jobName) => ({ name: jobName, data: expect.anything() })),
          );
        } else {
          expect(mocks.job.queue).toHaveBeenCalledTimes(jobs.length);
          for (const jobName of jobs) {
            expect(mocks.job.queue).toHaveBeenCalledWith({ name: jobName, data: expect.anything() });
          }
        }
      });

      it(`should not queue any jobs when ${item.name} fails`, async () => {
        mocks.job.run.mockResolvedValue(JobStatus.Failed);

        const result = sut.onJobRun(QueueName.BackgroundTask, item);
        if (isRetryableAssetProcessingJob(item.name)) {
          await expect(result).rejects.toThrow('reported failure');
        } else {
          await result;
        }

        expect(mocks.job.queueAll).not.toHaveBeenCalled();
      });
    }
  });
});
