module v_clk_case_analysis_mux (
    input  logic func_clk,
    input  logic scan_clk,
    input  logic test_mode,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    wire mclk = test_mode ? scan_clk : func_clk;
    always_ff @(posedge mclk or negedge rst_n) begin
        if (!rst_n) q_out <= 1'b0;
        else        q_out <= d_in;
    end
endmodule
