module b_rst_polarity_mismatch (
    input  logic clk_a,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    always_ff @(posedge clk_a or posedge rst_n) begin
        if (rst_n) q_out <= 1'b0;
        else       q_out <= d_in;
    end
endmodule
