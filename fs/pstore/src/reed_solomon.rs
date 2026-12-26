// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2002, Phil Karn, KA9Q
// Adaption to the kernel by Thomas Gleixner (tglx@kernel.org)
//
// Translated from Linux 7.3.5's lib/reed_solomon/ (reed_solomon.c,
// encode_rs.c and decode_rs.c, GPL-2.0).

//! A Reed-Solomon coder over bytes: `ROOTS` parity bytes repair up to
//! `ROOTS / 2` wrong bytes anywhere in a block of up to `255 - ROOTS`.
//! First root 0, primitive element 1, as ramoops uses it. No erasures.

/// Parity bytes per block (ramoops' `ecc-size` of 16).
pub const ROOTS: usize = 16;

/// The number of non-zero elements of the field, and the logarithm of 0.
const NN: usize = 255;

/// The tables of the field and the code's generator polynomial.
pub struct RsControl {
    alpha_to: [u8; NN + 1],
    index_of: [u8; NN + 1],
    /// In index form.
    genpoly: [u8; ROOTS + 1],
}

/// More errors than the code can repair (`-EBADMSG`).
#[derive(Debug, PartialEq, Eq)]
pub struct Uncorrectable;

impl RsControl {
    /// Linux's `init_rs(8, poly, 0, 1, ROOTS)`. `None` if `poly` is not
    /// primitive.
    pub fn new(poly: u32) -> Option<RsControl> {
        let mut rs = RsControl {
            alpha_to: [0; NN + 1],
            index_of: [0; NN + 1],
            genpoly: [0; ROOTS + 1],
        };
        // Generate Galois field lookup tables.
        rs.index_of[0] = NN as u8; // log(zero) = -inf
        rs.alpha_to[NN] = 0; // alpha**-inf = 0
        let mut sr = 1u32;
        for i in 0..NN {
            rs.index_of[sr as usize] = i as u8;
            rs.alpha_to[i] = sr as u8;
            sr <<= 1;
            if sr & 0x100 != 0 {
                sr ^= poly;
            }
            sr &= NN as u32;
        }
        // If it's not primitive, exit.
        if sr != u32::from(rs.alpha_to[0]) {
            return None;
        }
        // Form RS code generator polynomial from its roots.
        rs.genpoly[0] = 1;
        for root in 0..ROOTS {
            rs.genpoly[root + 1] = 1;
            for j in (1..=root).rev() {
                rs.genpoly[j] = if rs.genpoly[j] != 0 {
                    rs.genpoly[j - 1] ^ rs.alpha(rs.index(rs.genpoly[j]) + root)
                } else {
                    rs.genpoly[j - 1]
                };
            }
            // genpoly[0] can never be zero.
            rs.genpoly[0] = rs.alpha(rs.index(rs.genpoly[0]) + root);
        }
        // Convert genpoly[] to index form for quicker encoding.
        for i in 0..=ROOTS {
            rs.genpoly[i] = rs.index_of[rs.genpoly[i] as usize];
        }
        Some(rs)
    }

    /// The element whose logarithm is `power`, any number of times round.
    fn alpha(&self, power: usize) -> u8 {
        self.alpha_to[power % NN]
    }

    fn index(&self, element: u8) -> usize {
        usize::from(self.index_of[usize::from(element)])
    }

    /// The parity of `data` (`encode_rs8`), at most `255 - ROOTS` bytes.
    pub fn encode(&self, data: impl IntoIterator<Item = u8>) -> [u8; ROOTS] {
        let mut par = [0u8; ROOTS];
        for byte in data {
            let fb = self.index(byte ^ par[0]);
            par.copy_within(1.., 0);
            par[ROOTS - 1] = 0;
            // Feedback term is non-zero.
            if fb != NN {
                for (j, par) in par.iter_mut().enumerate() {
                    *par ^= self.alpha(fb + usize::from(self.genpoly[ROOTS - 1 - j]));
                }
            }
        }
        par
    }

    /// Repair `data` and its parity `par` in place (`decode_rs8`): how many
    /// bytes were wrong.
    pub fn decode(&self, data: &mut [u8], par: &mut [u8; ROOTS]) -> Result<usize, Uncorrectable> {
        let len = data.len();
        if len == 0 || len > NN - ROOTS {
            return Err(Uncorrectable);
        }
        let pad = NN - ROOTS - len;
        // Form the syndromes; i.e., evaluate data(x) at roots of g(x).
        let mut s = [0usize; ROOTS];
        let mut wrong = false;
        for (i, s) in s.iter_mut().enumerate() {
            let syn = data.iter().chain(par.iter()).fold(0u8, |syn, &byte| {
                if syn == 0 {
                    byte
                } else {
                    byte ^ self.alpha(self.index(syn) + i)
                }
            });
            wrong |= syn != 0;
            // Convert syndromes to index form.
            *s = self.index(syn);
        }
        if !wrong {
            return Ok(0);
        }

        // Berlekamp-Massey algorithm to determine the error locator
        // polynomial.
        let mut lambda = [0u8; ROOTS + 1];
        lambda[0] = 1;
        let mut b = [NN; ROOTS + 1];
        b[0] = 0;
        let mut el = 0;
        for r in 1..=ROOTS {
            // Compute discrepancy at the r-th step in poly-form.
            let mut discr = 0;
            for i in 0..r {
                if lambda[i] != 0 && s[r - i - 1] != NN {
                    discr ^= self.alpha(self.index(lambda[i]) + s[r - i - 1]);
                }
            }
            let discr = self.index(discr);
            let mut shifted = [NN; ROOTS + 1];
            shifted[1..].copy_from_slice(&b[..ROOTS]);
            if discr == NN {
                b = shifted; // B(x) <-- x*B(x)
                continue;
            }
            // T(x) <-- lambda(x) - discr*x*b(x)
            let mut t = lambda;
            for (t, &b) in t.iter_mut().zip(&shifted) {
                if b != NN {
                    *t ^= self.alpha(discr + b);
                }
            }
            if 2 * el < r {
                el = r - el;
                // B(x) <-- inv(discr) * lambda(x)
                for i in 0..=ROOTS {
                    b[i] = if lambda[i] == 0 {
                        NN
                    } else {
                        (self.index(lambda[i]) + NN - discr) % NN
                    };
                }
            } else {
                b = shifted;
            }
            lambda = t;
        }

        // Convert lambda to index form and compute deg(lambda(x)).
        let lambda = lambda.map(|element| self.index(element));
        let deg_lambda = lambda.iter().rposition(|&l| l != NN).unwrap_or(0);
        if deg_lambda == 0 {
            return Err(Uncorrectable);
        }

        // Find roots of the error locator polynomial by Chien search.
        let mut root = [0usize; ROOTS];
        let mut loc = [0usize; ROOTS];
        let mut count = 0;
        for i in 1..=NN {
            let k = i - 1;
            let q = (1..=deg_lambda)
                .filter(|&j| lambda[j] != NN)
                .fold(1, |q, j| q ^ self.alpha(lambda[j] + i * j));
            if q != 0 {
                continue; // Not a root
            }
            if k < pad {
                // Impossible error location. Uncorrectable error.
                return Err(Uncorrectable);
            }
            root[count] = i;
            loc[count] = k;
            count += 1;
            if count == deg_lambda {
                break;
            }
        }
        if deg_lambda != count {
            return Err(Uncorrectable);
        }

        // Compute error evaluator poly omega(x) = s(x)*lambda(x) (modulo
        // x**ROOTS), in index form.
        let mut omega = [NN; ROOTS];
        for i in 0..deg_lambda {
            let mut tmp = 0;
            for j in 0..=i {
                if s[i - j] != NN && lambda[j] != NN {
                    tmp ^= self.alpha(s[i - j] + lambda[j]);
                }
            }
            omega[i] = self.index(tmp);
        }

        // Compute error values in poly-form: num1 = omega(inv(X(l))), num2 =
        // inv(X(l))**(fcr-1) and den = lambda_pr(inv(X(l))).
        let mut errors = [0u8; ROOTS];
        let mut corrected = 0;
        for j in 0..count {
            let num1 = (0..deg_lambda)
                .filter(|&i| omega[i] != NN)
                .fold(0, |num, i| num ^ self.alpha(omega[i] + i * root[j]));
            if num1 == 0 {
                continue; // Nothing to correct at this position
            }
            let num2 = self.alpha(NN - root[j]);
            // lambda[i+1] for i even is the formal derivative lambda_pr of
            // lambda[i].
            let den = (0..=deg_lambda.min(ROOTS - 1) & !1)
                .step_by(2)
                .filter(|&i| lambda[i + 1] != NN)
                .fold(0, |den, i| den ^ self.alpha(lambda[i + 1] + i * root[j]));
            errors[j] = self.alpha(self.index(num1) + self.index(num2) + NN - self.index(den));
            corrected += 1;
        }

        // Compute the syndrome of the 'error' and check that it matches the
        // syndrome of the received word.
        for (i, &s) in s.iter().enumerate() {
            let tmp = (0..count).filter(|&j| errors[j] != 0).fold(0, |tmp, j| {
                tmp ^ self.alpha(self.index(errors[j]) + i * (NN - loc[j] - 1))
            });
            if tmp != self.alpha_to[s] {
                return Err(Uncorrectable);
            }
        }

        // Apply error to data and parity.
        for j in 0..count {
            let at = loc[j] - pad;
            if at < len {
                data[at] ^= errors[j];
            } else {
                par[at - len] ^= errors[j];
            }
        }
        Ok(corrected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(len: usize) -> std::vec::Vec<u8> {
        (0..len).map(|i| (i * 37 + i / 7) as u8).collect()
    }

    /// The parity of all-zero data is zero and that of a single 1 at the end
    /// is the generator polynomial, whose coefficients for the QR code's
    /// field and 16 roots are well known (59, 13, 104, ... as elements).
    #[test]
    fn the_generator_is_the_known_one() {
        let rs = RsControl::new(0x11d).unwrap();
        assert_eq!(rs.encode([0; 128]), [0; ROOTS]);
        assert_eq!(
            rs.encode([1]),
            [
                59, 13, 104, 189, 68, 209, 30, 8, 163, 65, 41, 229, 98, 50, 36, 59
            ]
        );
        // x**8 + 1 is not primitive.
        assert!(RsControl::new(0x101).is_none());
    }

    #[test]
    fn up_to_eight_wrong_bytes_are_repaired() {
        let rs = RsControl::new(0x11d).unwrap();
        for len in [1, 12, 128, 239] {
            let good = block(len);
            let parity = rs.encode(good.iter().copied());
            let mut state = 1u32;
            for errors in 0..=8 {
                for _ in 0..50 {
                    let mut all = good.clone();
                    all.extend(parity);
                    let mut places = std::collections::BTreeSet::new();
                    while places.len() < errors {
                        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                        places.insert((state >> 8) as usize % all.len());
                    }
                    for &at in &places {
                        all[at] ^= (state >> 16) as u8 | 1;
                    }
                    let (data, par) = all.split_at_mut(len);
                    let par: &mut [u8; ROOTS] = par.try_into().unwrap();
                    assert_eq!(rs.decode(data, par), Ok(errors), "{places:?} of {len}");
                    assert_eq!((&*data, *par), (&good[..], parity));
                }
            }
        }
    }

    #[test]
    fn too_many_are_noticed() {
        let rs = RsControl::new(0x11d).unwrap();
        let good = block(128);
        let parity = rs.encode(good.iter().copied());
        let mut data = good.clone();
        for at in 0..20 {
            data[at * 6] ^= 0x55 + at as u8;
        }
        let before = data.clone();
        assert_eq!(
            rs.decode(&mut data, &mut parity.clone()),
            Err(Uncorrectable)
        );
        assert_eq!(data, before);
    }
}
