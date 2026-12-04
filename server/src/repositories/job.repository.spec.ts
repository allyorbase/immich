import { ModuleRef } from '@nestjs/core';
import { JobName, JobStatus, QueueName } from 'src/enum';
import { ConfigRepository } from 'src/repositories/config.repository';
import { EventRepository } from 'src/repositories/event.repository';
import { JobRepository } from 'src/repositories/job.repository';
import { LoggingRepository } from 'src/repositories/logging.repository';
import { assetProcessingRetryOptions } from 'src/utils/job-retry';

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
      { name: JobName.PersonGenerateThumbnail, data: { id: 'person-1' } },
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
      { name: JobName.PersonGenerateThumbnail, data: { id: 'person-1' }, opts: { priority: 1 } },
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
