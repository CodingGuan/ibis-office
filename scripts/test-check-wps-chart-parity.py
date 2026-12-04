#!/usr/bin/env python3
"""Exercise the thresholds used in the desktop WPS chart report."""

import importlib.util
from pathlib import Path
import unittest

from PIL import Image, ImageDraw

spec = importlib.util.spec_from_file_location('parity', Path(__file__).with_name('check-wps-chart-parity.py'))
parity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(parity)


class ChartMetricsTest(unittest.TestCase):
    def setUp(self):
        self.reference = Image.new('RGB', (100, 100), 'white')

    def test_exact_pixel_boundary_passes_with_high_ssim(self):
        rendered = self.reference.copy()
        ImageDraw.Draw(rendered).rectangle((0, 0, 99, 1), fill=(254, 255, 255))
        result = parity.compare(self.reference, rendered)
        self.assertEqual(result['status'], 'pass')
        self.assertEqual(result['mismatch'], 200)
        self.assertEqual(result['pixel_gap_count'], 0)
        self.assertEqual(float(result['pixel_gap_pp']), 0)
        self.assertEqual(float(result['ssim_gap']), 0)
        self.assertAlmostEqual(float(result['mae_percent']), 200 * 100 / (10000 * 3 * 255), places=6)

        rendered.putpixel((0, 2), (254, 255, 255))
        result = parity.compare(self.reference, rendered)
        self.assertEqual(result['status'], 'pixel_mismatch')
        self.assertEqual(result['pixel_gap_count'], 1)
        self.assertAlmostEqual(float(result['pixel_gap_pp']), 0.01)
        self.assertGreaterEqual(float(result['ssim']), 0.99)

    def test_structure_can_fail_while_different_pixels_pass(self):
        rendered = self.reference.copy()
        ImageDraw.Draw(rendered).rectangle((45, 45, 54, 54), fill='black')
        result = parity.compare(self.reference, rendered)
        self.assertEqual(result['status'], 'ssim_mismatch')
        self.assertEqual(float(result['mismatch_percent']), 1.0)
        self.assertLess(float(result['ssim']), 0.99)
        self.assertAlmostEqual(float(result['ssim_gap']), 0.99 - float(result['ssim']))
        self.assertEqual(result['mismatch_bounds'], '45,45,55,55')
        self.assertEqual(result['dominant_region'], 'middle_center')
        self.assertEqual(float(result['dominant_region_share_percent']), 100)

    def test_both_metrics_can_fail(self):
        rendered = Image.new('RGB', self.reference.size, 'black')
        self.assertEqual(parity.compare(self.reference, rendered)['status'], 'pixel_and_ssim_mismatch')

    def test_identical_tiny_images_pass(self):
        image = Image.new('RGB', (1, 1), 'white')
        result = parity.compare(image, image)
        self.assertEqual(result['status'], 'pass')
        self.assertEqual(float(result['ssim']), 1.0)

    def test_dimensions_must_match(self):
        smaller = self.reference.crop((0, 0, 99, 100))
        self.assertEqual(parity.compare(self.reference, smaller), {'status': 'size_mismatch'})

    def test_transparency_is_measured_even_when_white_appearance_matches(self):
        reference = self.reference.convert('RGBA')
        rendered = reference.copy()
        ImageDraw.Draw(rendered).rectangle((0, 0, 9, 9), fill=(255, 255, 255, 0))
        result = parity.compare_pngs(reference, rendered)
        self.assertEqual(result['white_status'], 'pass')
        self.assertEqual(float(result['mismatch_percent']), 0.0)
        self.assertEqual(float(result['black_mismatch_percent']), 1.0)
        self.assertEqual(result['black_status'], 'ssim_mismatch')
        self.assertGreater(float(result['black_ssim_gap']), 0)
        self.assertEqual(result['status'], 'black_appearance_mismatch')
        self.assertEqual(result['alpha_mismatch'], 100)
        self.assertEqual(float(result['alpha_mismatch_percent']), 1.0)
        self.assertEqual(float(result['alpha_mae_percent']), 1.0)
        self.assertEqual(result['reference_alpha'], 'opaque')
        self.assertEqual(result['rendered_alpha'], 'has_transparency')

    def test_hidden_rgb_is_ignored_on_both_backgrounds(self):
        reference = self.reference.convert('RGBA')
        reference.putpixel((0, 0), (1, 2, 3, 0))
        rendered = reference.copy()
        rendered.putpixel((0, 0), (100, 110, 120, 0))
        result = parity.compare_pngs(reference, rendered)
        self.assertEqual(result['status'], 'pass')
        self.assertEqual(result['alpha_mismatch'], 0)
        self.assertEqual(result['black_mismatch'], 0)
        self.assertEqual(result['mismatch'], 0)

    def test_blank_reference_has_alpha_comparison_but_no_appearance_verdict(self):
        reference = Image.new('RGBA', self.reference.size, (20, 30, 40, 0))
        for rendered, expected in [(self.reference.convert('RGBA'), 10000), (reference, 0)]:
            with self.subTest(changed_alpha_pixels=expected):
                result = parity.compare_pngs(reference, rendered)
                self.assertEqual(result['status'], 'blank_reference')
                self.assertEqual(result['reference_alpha'], 'fully_transparent')
                self.assertEqual(result['alpha_mismatch'], expected)
                self.assertNotIn('ssim', result)
                self.assertNotIn('black_ssim', result)

    def test_opaque_images_only_need_one_background(self):
        image = self.reference.convert('RGBA')
        result = parity.compare_pngs(image, image)
        self.assertEqual(result['status'], 'pass')
        self.assertEqual(result['white_status'], 'pass')
        self.assertEqual(result['alpha_mismatch'], 0)
        self.assertNotIn('black_ssim', result)

    def test_alpha_is_not_matched_across_different_dimensions(self):
        reference = self.reference.convert('RGBA')
        rendered = reference.crop((0, 0, 99, 100))
        result = parity.compare_pngs(reference, rendered)
        self.assertEqual(result['status'], 'size_mismatch')
        self.assertEqual(result['size_status'], 'mismatch')
        self.assertNotIn('alpha_mismatch', result)
        self.assertNotIn('pixel_gap_pp', result)
        self.assertNotIn('ssim_gap', result)

    def test_blank_reference_is_detected_at_a_different_size(self):
        reference = Image.new('RGBA', (99, 100))
        rendered = self.reference.convert('RGBA')
        result = parity.compare_pngs(reference, rendered)
        self.assertEqual(result['status'], 'blank_reference')
        self.assertEqual(result['size_status'], 'mismatch')
        self.assertEqual(result['reference_visible_percent'], '0.000000')
        self.assertEqual(result['rendered_visible_percent'], '100.000000')
        self.assertNotIn('alpha_mismatch', result)
        self.assertNotIn('ssim', result)


if __name__ == '__main__':
    unittest.main()
