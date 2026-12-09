module b_io_output_async_contract (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic [3:0] d_a,
    output logic [3:0] q_out
);
    always_ff @(posedge clk_a) q_out <= d_a;
endmodule
