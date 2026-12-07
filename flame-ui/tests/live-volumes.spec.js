import { test, expect } from '@playwright/test';

const liveURL = process.env.FLAME_E2E_URL;
const volumeName = process.env.E2E_VOLUME_NAME;

test('live Volumes page shows the provisioned NFS volume in its cluster', async ({ page }) => {
  test.skip(!liveURL || !volumeName, 'Requires a deployed Flame and a provisioned NFS volume.');
  const loadVolumes = id => page.waitForResponse(response =>
    response.request().method() === 'GET' &&
    new URL(response.url()).pathname === `/api/connections/${id}/volumes`);

  await page.goto('/');
  const selector = page.getByRole('combobox', { name: 'Cluster', exact: true });
  await expect(selector).toHaveValue('flame-1');

  const first = loadVolumes('flame-1');
  await page.getByRole('link', { name: 'Volumes', exact: true }).click();
  const response = await first;
  expect(response.ok()).toBe(true);
  const provisioned = (await response.json()).items.find(item => item.name === volumeName);
  expect(provisioned?.driverName).toBeTruthy();
  await expect(page.getByRole('heading', { name: 'Volumes', exact: true, level: 1 })).toBeVisible();
  const volume = page.getByRole('button', { name: volumeName, exact: true });
  const row = page.getByRole('row').filter({ has: volume });
  await expect(row.getByRole('cell', { name: 'Ready', exact: true })).toBeVisible();
  await expect(row.getByRole('cell', { name: 'nfs', exact: true })).toBeVisible();
  await volume.click();
  await expect(page.getByRole('dialog')).toContainText(provisioned.driverName);
  await page.getByRole('button', { name: 'Close details' }).click();

  const second = loadVolumes('flame-2');
  await selector.selectOption('flame-2');
  expect((await second).ok()).toBe(true);
  await expect(page.getByRole('heading', { name: 'No volumes yet' })).toBeVisible();
  await expect(volume).toHaveCount(0);
});
