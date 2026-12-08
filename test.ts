// Fannkuch-redux (n=7), a heavier end-to-end compiler/runtime workload.
// Expected result: checksum 228, maximum flips 16.

function reversePrefix(values: number[], length: number): number {
  let left: number = 0;
  let right: number = length - 1;
  while (left < right) {
    let temp: number = values[left];
    values[left] = values[right];
    values[right] = temp;
    left = left + 1;
    right = right - 1;
  }
  return 0;
}

function countFlips(values: number[]): number {
  let flips: number = 0;
  while (!(values[0] === 0)) {
    reversePrefix(values, values[0] + 1);
    flips = flips + 1;
  }
  return flips;
}

function main(): number {
  let n: number = 7;
  let perm: number[] = [0, 0, 0, 0, 0, 0, 0];
  let count: number[] = [0, 0, 0, 0, 0, 0, 0];
  for (let i: number = 0; i < n; i = i + 1) {
    perm[i] = i;
  }

  let checksum: number = 0;
  let maxFlips: number = 0;
  let permutationCount: number = 0;
  let r: number = n;
  let done: boolean = false;

  while (!done) {
    while (r > 1) {
      count[r - 1] = r;
      r = r - 1;
    }

    if (!(perm[0] === 0)) {
      let work: number[] = [0, 0, 0, 0, 0, 0, 0];
      for (let j: number = 0; j < n; j = j + 1) {
        work[j] = perm[j];
      }
      let flips: number = countFlips(work);
      if (permutationCount % 2 === 0) {
        checksum = checksum + flips;
      } else {
        checksum = checksum - flips;
      }
      if (flips > maxFlips) {
        maxFlips = flips;
      }
    }
    permutationCount = permutationCount + 1;

    let advanced: boolean = false;
    while (!advanced && !done) {
      if (r === n) {
        done = true;
      } else {
        let first: number = perm[0];
        for (let j: number = 0; j < r; j = j + 1) {
          perm[j] = perm[j + 1];
        }
        perm[r] = first;
        count[r] = count[r] - 1;
        if (count[r] > 0) {
          advanced = true;
        } else {
          r = r + 1;
        }
      }
    }
    if (done) {
      done = true;
    }
  }

  console.log("Fannkuch-redux n=7");
  console.log(checksum);
  console.log(maxFlips);
  console.log(permutationCount);
  return 0;
}
