module b_io_unconstrained_two_domains (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic [3:0] raw_in,
    output logic [3:0] qa,
    output logic [3:0] qb
);
    always_ff @(posedge clk_a) qa <= raw_in;
    always_ff @(posedge clk_b) qb <= raw_in;
endmodule
