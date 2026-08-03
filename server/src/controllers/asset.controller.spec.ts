import { AssetController } from 'src/controllers/asset.controller';
import { AssetMetadataKey } from 'src/enum';
import { AssetService } from 'src/services/asset.service';
import request from 'supertest';
import { factory } from 'test/small.factory';
import { ControllerContext, controllerSetup, mockBaseService } from 'test/utils';

describe(AssetController.name, () => {
  let ctx: ControllerContext;
  const service = mockBaseService(AssetService);

  beforeAll(async () => {
    ctx = await controllerSetup(AssetController, [{ provide: AssetService, useValue: service }]);
    return () => ctx.close();
  });

  beforeEach(() => {
    ctx.reset();
    service.resetAllMocks();
  });

  describe('PUT /assets', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).put(`/assets`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid uuid', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put(`/assets`)
        .send({ ids: ['123'] });

      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['ids', 0], message: 'Invalid UUID' }]));
    });

    it('should require duplicateId to be a string', async () => {
      const id = factory.uuid();
      const { status, body } = await request(ctx.getHttpServer())
        .put(`/assets`)
        .send({ ids: [id], duplicateId: true });

      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['duplicateId'], message: 'Invalid input: expected string, received boolean' },
        ]),
      );
    });

    it('should accept a null duplicateId', async () => {
      const id = factory.uuid();
      await request(ctx.getHttpServer())
        .put(`/assets`)
        .send({ ids: [id], duplicateId: null });

      expect(service.updateAll).toHaveBeenCalledWith(undefined, expect.objectContaining({ duplicateId: null }));
    });
  });

  describe('DELETE /assets', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer())
        .delete(`/assets`)
        .send({ ids: [factory.uuid()] });
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid uuid', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .delete(`/assets`)
        .send({ ids: ['123'] });

      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['ids', 0], message: 'Invalid UUID' }]));
    });
  });

  describe('GET /assets/:id', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).get(`/assets/${factory.uuid()}`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).get(`/assets/123`);
      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['id'], message: 'Invalid UUID' }]));
    });
  });

  describe('PUT /assets/copy', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).get(`/assets/copy`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require target and source id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).put('/assets/copy').send({});
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['sourceId'], message: 'Invalid input: expected string, received undefined' },
          { path: ['targetId'], message: 'Invalid input: expected string, received undefined' },
        ]),
      );
    });

    it('should work', async () => {
      const { status } = await request(ctx.getHttpServer())
        .put('/assets/copy')
        .send({ sourceId: factory.uuid(), targetId: factory.uuid() });
      expect(status).toBe(204);
    });
  });

  describe('PUT /assets/metadata', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).put(`/assets/metadata`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid assetId', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put('/assets/metadata')
        .send({ items: [{ assetId: '123', key: 'test', value: {} }] });
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([{ path: ['items', 0, 'assetId'], message: 'Invalid UUID' }]),
      );
    });

    it('should require a key', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put('/assets/metadata')
        .send({ items: [{ assetId: factory.uuid(), value: {} }] });
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['items', 0, 'key'], message: 'Invalid input: expected string, received undefined' },
        ]),
      );
    });

    it('should work', async () => {
      const { status } = await request(ctx.getHttpServer())
        .put('/assets/metadata')
        .send({ items: [{ assetId: factory.uuid(), key: AssetMetadataKey.MobileApp, value: { iCloudId: '123' } }] });
      expect(status).toBe(200);
    });
  });

  describe('DELETE /assets/metadata', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).delete(`/assets/metadata`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid assetId', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .delete('/assets/metadata')
        .send({ items: [{ assetId: '123', key: 'test' }] });
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([{ path: ['items', 0, 'assetId'], message: 'Invalid UUID' }]),
      );
    });

    it('should require a key', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .delete('/assets/metadata')
        .send({ items: [{ assetId: factory.uuid() }] });
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['items', 0, 'key'], message: 'Invalid input: expected string, received undefined' },
        ]),
      );
    });

    it('should work', async () => {
      const { status } = await request(ctx.getHttpServer())
        .delete('/assets/metadata')
        .send({ items: [{ assetId: factory.uuid(), key: AssetMetadataKey.MobileApp }] });
      expect(status).toBe(204);
    });
  });

  describe('PUT /assets/:id', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).get(`/assets/123`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).put(`/assets/123`);
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: [], message: 'Invalid input: expected object, received undefined' },
        ]),
      );
    });

    it('should reject invalid gps coordinates', async () => {
      for (const [test, errors] of [
        [{ latitude: 12 }, [{ path: [], message: 'Latitude and longitude must be provided together' }]],
        [{ longitude: 12 }, [{ path: [], message: 'Latitude and longitude must be provided together' }]],
        [
          { latitude: 12, longitude: 'abc' },
          [{ path: ['longitude'], message: 'Invalid input: expected number, received string' }],
        ],
        [
          { latitude: 'abc', longitude: 12 },
          [{ path: ['latitude'], message: 'Invalid input: expected number, received string' }],
        ],
        [
          { latitude: null, longitude: 12 },
          [{ path: ['latitude'], message: 'Invalid input: expected number, received null' }],
        ],
        [
          { latitude: 12, longitude: null },
          [{ path: ['longitude'], message: 'Invalid input: expected number, received null' }],
        ],
        [{ latitude: 91, longitude: 12 }, [{ path: ['latitude'], message: 'Too big: expected number to be <=90' }]],
        [{ latitude: -91, longitude: 12 }, [{ path: ['latitude'], message: 'Too small: expected number to be >=-90' }]],
        [
          { latitude: 12, longitude: -181 },
          [{ path: ['longitude'], message: 'Too small: expected number to be >=-180' }],
        ],
        [{ latitude: 12, longitude: 181 }, [{ path: ['longitude'], message: 'Too big: expected number to be <=180' }]],
      ] as const) {
        const { status, body } = await request(ctx.getHttpServer()).put(`/assets/${factory.uuid()}`).send(test);
        expect(status).toBe(400);
        expect(body).toEqual(factory.responses.validationError(errors));
      }
    });

    it('should reject invalid rating', async () => {
      for (const [test, errors] of [
        [{ rating: 7 }, [{ path: ['rating'], message: 'Too big: expected number to be <=5' }]],
        [{ rating: 3.5 }, [{ path: ['rating'], message: 'Invalid input: expected int, received number' }]],
        [{ rating: -2 }, [{ path: ['rating'], message: 'Too small: expected number to be >=-1' }]],
        [
          { rating: 0 },
          [
            {
              path: ['rating'],
              message: 'Rating must be -1 (rejected), 1–5 (starred), or null (unrated); 0 is not valid',
            },
          ],
        ],
      ] as const) {
        const { status, body } = await request(ctx.getHttpServer()).put(`/assets/${factory.uuid()}`).send(test);
        expect(status).toBe(400);
        expect(body).toEqual(factory.responses.validationError(errors));
      }
    });

    it('should leave correct ratings as-is', async () => {
      const assetId = factory.uuid();
      for (const test of [{ rating: 1 }, { rating: 5 }]) {
        const { status } = await request(ctx.getHttpServer()).put(`/assets/${assetId}`).send(test);
        expect(service.update).toHaveBeenCalledWith(undefined, assetId, test);
        expect(status).toBe(200);
      }
    });
  });

  describe('GET /assets/statistics', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).get(`/assets/statistics`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });
  });

  describe('GET /assets/:id/metadata', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).get(`/assets/${factory.uuid()}/metadata`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });
  });

  describe('PUT /assets/:id/metadata', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).put(`/assets/${factory.uuid()}/metadata`).send({ items: [] });
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).put(`/assets/123/metadata`).send({ items: [] });
      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['id'], message: 'Invalid UUID' }]));
    });

    it('should require items to be an array', async () => {
      const { status, body } = await request(ctx.getHttpServer()).put(`/assets/${factory.uuid()}/metadata`).send({});
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['items'], message: 'Invalid input: expected array, received undefined' },
        ]),
      );
    });

    it('should require each item to have a valid key', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put(`/assets/${factory.uuid()}/metadata`)
        .send({ items: [{ value: { some: 'value' } }] });
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['items', 0, 'key'], message: 'Invalid input: expected string, received undefined' },
        ]),
      );
    });

    it('should require each item to have a value', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put(`/assets/${factory.uuid()}/metadata`)
        .send({ items: [{ key: 'mobile-app', value: null }] });
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['items', 0, 'value'], message: 'Invalid input: expected record, received null' },
        ]),
      );
    });

    describe(AssetMetadataKey.MobileApp, () => {
      it('should accept valid data and pass to service correctly', async () => {
        const assetId = factory.uuid();
        const { status } = await request(ctx.getHttpServer())
          .put(`/assets/${assetId}/metadata`)
          .send({ items: [{ key: 'mobile-app', value: { iCloudId: '123' } }] });
        expect(service.upsertMetadata).toHaveBeenCalledWith(undefined, assetId, {
          items: [{ key: 'mobile-app', value: { iCloudId: '123' } }],
        });
        expect(status).toBe(200);
      });

      it('should work without iCloudId', async () => {
        const assetId = factory.uuid();
        const { status } = await request(ctx.getHttpServer())
          .put(`/assets/${assetId}/metadata`)
          .send({ items: [{ key: 'mobile-app', value: {} }] });
        expect(service.upsertMetadata).toHaveBeenCalledWith(undefined, assetId, {
          items: [{ key: 'mobile-app', value: {} }],
        });
        expect(status).toBe(200);
      });
    });
  });

  describe('GET /assets/:id/metadata/:key', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).get(`/assets/${factory.uuid()}/metadata/mobile-app`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).get(`/assets/123/metadata/mobile-app`);
      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['id'], message: 'Invalid UUID' }]));
    });
  });

  describe('PUT /assets/:id/edits', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).put(`/assets/${factory.uuid()}/edits`).send({ edits: [] });
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should accept valid edits and pass to service correctly', async () => {
      const edits = [
        {
          action: 'crop',
          parameters: {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
          },
        },
      ];

      const assetId = factory.uuid();
      const { status } = await request(ctx.getHttpServer()).put(`/assets/${assetId}/edits`).send({
        edits,
      });

      expect(service.editAsset).toHaveBeenCalledWith(undefined, assetId, { edits });
      expect(status).toBe(200);
    });

    it('should require a valid id', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put(`/assets/123/edits`)
        .send({
          edits: [
            {
              action: 'crop',
              parameters: {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
              },
            },
          ],
        });

      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['id'], message: 'Invalid UUID' }]));
    });

    it('should check the action and parameters discriminator', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put(`/assets/${factory.uuid()}/edits`)
        .send({
          edits: [
            {
              action: 'rotate',
              parameters: {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
              },
            },
          ],
        });

      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          {
            path: ['edits', 0, 'parameters'],
            message: expect.stringContaining("Invalid parameters for action 'rotate', expecting keys: angle"),
          },
        ]),
      );
    });

    it('should require at least one edit', async () => {
      const { status, body } = await request(ctx.getHttpServer())
        .put(`/assets/${factory.uuid()}/edits`)
        .send({ edits: [] });
      expect(status).toBe(400);
      expect(body).toEqual(
        factory.responses.validationError([
          { path: ['edits'], message: 'Too small: expected array to have >=1 items' },
        ]),
      );
    });
  });

  describe('POST /assets/:id/edits/preview/prepare', () => {
    it('authenticates and prepares an uncached editor source', async () => {
      const assetId = factory.uuid();
      const prepared = {
        cacheKey: 'b'.repeat(64),
        state: 'ready' as const,
        cameraModel: 'X-T5' as const,
        width: 1449,
        height: 966,
        cacheHit: false,
        elapsedMs: 123,
      };
      service.prepareFujiAsset.mockResolvedValue(prepared);

      const response = await request(ctx.getHttpServer()).post(`/assets/${assetId}/edits/preview/prepare`);

      expect(ctx.authenticate).toHaveBeenCalled();
      expect(service.prepareFujiAsset).toHaveBeenCalledWith(undefined, assetId, expect.any(AbortSignal));
      expect(response.status).toBe(200);
      expect(response.headers['cache-control']).toBe('private, no-store, no-transform');
      expect(response.body).toEqual(prepared);
    });

    it('requires a valid asset id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).post('/assets/123/edits/preview/prepare');

      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['id'], message: 'Invalid UUID' }]));
      expect(service.prepareFujiAsset).not.toHaveBeenCalled();
    });
  });

  describe('POST /assets/:id/edits/preview', () => {
    const edits = [
      {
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

    it('is authenticated and streams an uncached JPEG with preview identity headers', async () => {
      const assetId = factory.uuid();
      const requestId = factory.uuid();
      const recipeRevision = 'a'.repeat(64);
      const jpeg = Buffer.from([0xff, 0xd8, 0x00, 0xff, 0xd9]);
      service.previewFujiAsset.mockResolvedValue({
        data: jpeg,
        requestId,
        recipeRevision,
        width: 960,
        height: 1440,
      });

      const response = await request(ctx.getHttpServer()).post(`/assets/${assetId}/edits/preview`).send({ edits });

      expect(ctx.authenticate).toHaveBeenCalled();
      expect(service.previewFujiAsset).toHaveBeenCalledWith(undefined, assetId, { edits }, expect.any(AbortSignal));
      expect(response.status).toBe(200);
      expect(response.headers['content-type']).toMatch(/^image\/jpeg/);
      expect(response.headers['cache-control']).toBe('private, no-store, no-transform');
      expect(response.headers['x-fuji-request-id']).toBe(requestId);
      expect(response.headers['x-fuji-recipe-revision']).toBe(recipeRevision);
      expect(response.headers['x-fuji-image-width']).toBe('960');
      expect(response.headers['x-fuji-image-height']).toBe('1440');
      expect(Buffer.from(response.body)).toEqual(jpeg);
    });

    it('requires a valid asset id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).post('/assets/123/edits/preview').send({ edits });

      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['id'], message: 'Invalid UUID' }]));
      expect(service.previewFujiAsset).not.toHaveBeenCalled();
    });
  });

  describe('DELETE /assets/:id/metadata/:key', () => {
    it('should be an authenticated route', async () => {
      await request(ctx.getHttpServer()).delete(`/assets/${factory.uuid()}/metadata/mobile-app`);
      expect(ctx.authenticate).toHaveBeenCalled();
    });

    it('should require a valid id', async () => {
      const { status, body } = await request(ctx.getHttpServer()).delete(`/assets/123/metadata/mobile-app`);
      expect(status).toBe(400);
      expect(body).toEqual(factory.responses.validationError([{ path: ['id'], message: 'Invalid UUID' }]));
    });
  });
});
