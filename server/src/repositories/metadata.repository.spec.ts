import { ExifTool } from 'exiftool-vendored';
import { LoggingRepository } from 'src/repositories/logging.repository.js';
import { MetadataRepository } from 'src/repositories/metadata.repository.js';

describe(MetadataRepository.name, () => {
  let sut: MetadataRepository;

  beforeEach(() => {
    sut = new MetadataRepository({ setContext: vi.fn(), warn: vi.fn() } as unknown as LoggingRepository);
  });

  afterEach(async () => {
    await sut.teardown();
    vi.restoreAllMocks();
  });

  it('propagates original-file read failures in strict mode', async () => {
    const error = new Error('File not found');
    vi.spyOn(ExifTool.prototype, 'read').mockRejectedValue(error);
    await expect(sut.readTags('/missing.jpg', { throwOnError: true })).rejects.toBe(error);
  });

  it('treats an ExifTool Error tag as a failure in strict mode', async () => {
    vi.spyOn(ExifTool.prototype, 'read').mockResolvedValue({ SourceFile: '/missing.jpg', Error: 'File not found' });
    await expect(sut.readTags('/missing.jpg', { throwOnError: true })).rejects.toThrow('File not found');
  });

  it('keeps optional metadata reads tolerant', async () => {
    vi.spyOn(ExifTool.prototype, 'read').mockRejectedValue(new Error('missing sidecar'));
    await expect(sut.readTags('/optional.xmp')).resolves.toEqual({});
  });

  it('preserves readable metadata and non-fatal warnings', async () => {
    const tags = { SourceFile: '/photo.jpg', ImageWidth: 5844, ImageHeight: 3896, Warning: 'Minor EXIF warning' };
    vi.spyOn(ExifTool.prototype, 'read').mockResolvedValue(tags);
    await expect(sut.readTags('/photo.jpg', { throwOnError: true })).resolves.toEqual(tags);
  });
});
