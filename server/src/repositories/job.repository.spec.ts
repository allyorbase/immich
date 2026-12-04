import { ModuleRef } from '@nestjs/core';
import { Queue } from 'bullmq';
import { JobName, JobStatus, QueueCleanType, QueueName } from 'src/enum.js';
import { ConfigRepository } from 'src/repositories/config.repository.js';
import { EventRepository } from 'src/repositories/event.repository.js';
import { JobRepository } from 'src/repositories/job.repository.js';
import { LoggingRepository } from 'src/repositories/logging.repository.js';
import { assetProcessingRetryOptions } from 'src/utils/job-retry.js';
import { getMocks } from 'test/utils.js';

const newFailedQueue = (count: number) => {
  const failed = Array.from({ length: count }, (_, index) => `job-${index}`);
  const clean = vitest.fn<Queue['clean']>((grace, limit, type) => {
    expect(grace).toBe(0);
    expect(type).toBe('failed');
    return Promise.resolve(failed.splice(0, limit > 0 ? limit : failed.length));
  });
  return { failed, clean };
};

const newJobRepository = (queue: Pick<Queue, 'clean'>) => {
  const moduleRef = { get: () => queue } as unknown as ModuleRef;
  const { config, event, logger } = getMocks();
  return new JobRepository(
    moduleRef,
    config as unknown as ConfigRepository,
    event as unknown as EventRepository,
    logger as unknown as LoggingRepository,
  );
};

describe(JobRepository.name, () => {
  describe('clear', () => {
    it('should remove every failed job when there are more than a thousand', async () => {
      const queue = newFailedQueue(2500);
      const sut = newJobRepository(queue);

      await expect(sut.clear(QueueName.ThumbnailGeneration, QueueCleanType.Failed)).resolves.toBe(2500);

      expect(queue.failed).toHaveLength(0);
    });
  });
});

describe(JobRepository.name, () => {
  const setup = () => {
    const queue = { add: vi.fn().mockResolvedValue({}), addBulk: vi.fn().mockResolvedValue([]) };
    const sut = new JobRepository(
      { get: () => queue } as unknown as ModuleRef,
      {} as ConfigRepository,
      {} as EventRepository,
      { setContext: vi.fn() } as unknown as LoggingRepository,
    );
    for (const jobName of Object.values(JobName)) {
      sut['handlers'][jobName] = {
        jobName,
        queueName: QueueName.BackgroundTask,
        handler: () => Promise.resolve(JobStatus.Success),
        label: 'test',
      };
    }
    return { sut, queue };
  };

  it.each([JobName.AssetExtractMetadata, JobName.AssetGenerateThumbnails] as const)(
    'passes retry settings through the actual BullMQ opts field for %s',
    async (name) => {
      const { sut, queue } = setup();
      await sut.queue({ name, data: { id: 'asset-1', source: 'upload' } });
      expect(queue.addBulk).toHaveBeenCalledWith([
        {
          name,
          data: { id: 'asset-1', source: 'upload' },
          opts: { attempts: 6, backoff: { type: 'exponential', delay: 5000 }, removeOnFail: false },
        },
      ]);
      expect(queue.add).not.toHaveBeenCalled();
    },
  );

  it('preserves retry, delay, and priority settings for other batched jobs', async () => {
    const { sut, queue } = setup();
    await sut.queueAll([
      { name: JobName.FujiFileCleanup, data: { delay: 1000 } },
      { name: JobName.PersonGenerateThumbnail, data: { ownerId: 'user-1', personGroupId: 'person-1' } },
    ]);
    expect(queue.addBulk).toHaveBeenCalledWith([
      {
        name: JobName.FujiFileCleanup,
        data: { delay: 1000 },
        opts: {
          attempts: 10,
          backoff: { type: 'exponential', delay: 5000 },
          delay: 1000,
        },
      },
      {
        name: JobName.PersonGenerateThumbnail,
        data: { ownerId: 'user-1', personGroupId: 'person-1' },
        opts: { priority: 1 },
      },
    ]);
  });

  it('keeps job IDs on the single-add path and leaves unrelated jobs without new retries', async () => {
    const { sut, queue } = setup();
    await sut.queueAll([
      { name: JobName.StorageTemplateMigrationSingle, data: { id: 'asset-1' } },
      { name: JobName.FileDelete, data: { files: [] } },
    ]);
    expect(queue.add).toHaveBeenCalledWith(
      JobName.StorageTemplateMigrationSingle,
      { id: 'asset-1' },
      { jobId: 'asset-1' },
    );
    expect(queue.addBulk).toHaveBeenCalledWith([{ name: JobName.FileDelete, data: { files: [] }, opts: undefined }]);
    expect(assetProcessingRetryOptions.removeOnFail).toBe(false);
  });
});
