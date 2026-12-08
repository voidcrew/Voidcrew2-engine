# Associative-key ownership

Source review distinguishes the ordinary list's borrowed tree key (its vector
owns the reference) from alist key insertion. Setup and reading use separate
frames so ListSet's persistent scratch B cannot masquerade as a tree-owned key.
Vector, association and alist counts and final-key release are compared against
generated DreamDaemon results. Stock 516.1689 releases alist keys on destruction,
Cut, and Remove. All three boundaries have independent checks.
